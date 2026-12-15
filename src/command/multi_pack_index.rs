//! `libra multi-pack-index` — hidden plumbing command for writing a Git-compatible
//! Multi-Pack Index (`objects/pack/multi-pack-index`, MIDX v1, SHA-1).

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use byteorder::{BigEndian, WriteBytesExt};
use clap::{Parser, Subcommand};
use git_internal::hash::HashKind;
use sha1::{Digest, Sha1};

use crate::utils::{
    error::{CliError, CliResult, StableErrorCode},
    output::OutputConfig,
    path, util,
};

pub const MULTI_PACK_INDEX_EXAMPLES: &str = "\
EXAMPLES:
    libra multi-pack-index write                Write objects/pack/multi-pack-index from existing pack idx files
    libra multi-pack-index --object-dir .libra/objects write
                                                Specify the repository object directory explicitly";

/// Write and inspect multi-pack index files (hidden plumbing command).
#[derive(Parser, Debug)]
#[command(after_help = MULTI_PACK_INDEX_EXAMPLES)]
pub struct MultiPackIndexArgs {
    /// Object directory containing `pack/` (defaults to the repository objects directory).
    #[arg(long = "object-dir", value_name = "DIR", global = true)]
    pub object_dir: Option<PathBuf>,
    #[command(subcommand)]
    pub command: MultiPackIndexSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum MultiPackIndexSubcommand {
    /// Write a MIDX v1 file indexing every pack `.idx` in `objects/pack`.
    Write {
        /// Suppress progress reporting.
        #[arg(id = "midx_no_progress", long = "no-progress", hide = true)]
        no_progress: bool,
    },
}

const MIDX_SIGNATURE: &[u8; 4] = b"MIDX";
const MIDX_VERSION: u8 = 1;
const MIDX_HASH_VERSION_SHA1: u8 = 1;
const CHUNK_PNAM: &[u8; 4] = b"PNAM";
const CHUNK_OIDF: &[u8; 4] = b"OIDF";
const CHUNK_OIDL: &[u8; 4] = b"OIDL";
const CHUNK_OOFF: &[u8; 4] = b"OOFF";
const CHUNK_LOFF: &[u8; 4] = b"LOFF";
const SHA1_LEN: usize = 20;

pub async fn execute(args: MultiPackIndexArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: MultiPackIndexArgs, _output: &OutputConfig) -> CliResult<()> {
    util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    if git_internal::hash::get_hash_kind() != HashKind::Sha1 {
        return Err(CliError::fatal(
            "multi-pack-index write only supports SHA-1 repositories (MIDX v1)",
        )
        .with_stable_code(StableErrorCode::Unsupported)
        .with_exit_code(128));
    }

    let objects_dir = resolve_objects_dir(args.object_dir.as_deref())?;

    match args.command {
        MultiPackIndexSubcommand::Write { .. } => write_midx(&objects_dir),
    }
}

fn resolve_objects_dir(requested: Option<&Path>) -> CliResult<PathBuf> {
    let repo_objects = path::objects();
    let canonical_repo_objects = fs::canonicalize(&repo_objects).map_err(|e| {
        CliError::fatal(format!(
            "cannot resolve repository objects directory '{}': {e}",
            repo_objects.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let Some(dir) = requested else {
        return Ok(canonical_repo_objects);
    };
    let canonical_requested = fs::canonicalize(dir).map_err(|e| {
        CliError::fatal(format!(
            "cannot resolve --object-dir '{}': {e}",
            dir.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(129)
    })?;
    if canonical_requested != canonical_repo_objects {
        return Err(CliError::command_usage(format!(
            "--object-dir '{}' must point to the repository objects directory '{}'",
            dir.display(),
            repo_objects.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(129));
    }
    Ok(canonical_requested)
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_be_bytes(arr))
}

fn read_u64_be(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset + 8)?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    Some(u64::from_be_bytes(arr))
}

/// Parse a SHA-1 pack `.idx` (v1 or v2) strictly from bytes, failing closed on
/// truncation, bad fanout tables, invalid large-offset indices, or checksum mismatches.
fn parse_sha1_idx_bytes(bytes: &[u8], display_name: &str) -> CliResult<Vec<([u8; SHA1_LEN], u64)>> {
    let corrupt = |msg: &str| {
        CliError::fatal(format!("corrupt pack index '{display_name}': {msg}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    };

    if bytes.len() < 256 * 4 + SHA1_LEN * 2 {
        return Err(corrupt("file is truncated"));
    }

    // Verify trailing SHA-1 checksum over all preceding bytes.
    let body_len = bytes.len() - SHA1_LEN;
    let computed: [u8; SHA1_LEN] = Sha1::digest(&bytes[..body_len]).into();
    if bytes[body_len..] != computed {
        return Err(corrupt("checksum mismatch"));
    }

    let is_v2 = bytes.starts_with(&[0xff, b't', b'O', b'c']);
    if is_v2 {
        let version = read_u32_be(bytes, 4).ok_or_else(|| corrupt("missing v2 version"))?;
        if version != 2 {
            return Err(corrupt(&format!(
                "unsupported pack index version {version}"
            )));
        }
        let fanout_start = 8;
        let fanout_end = fanout_start + 256 * 4;
        if bytes.len() < fanout_end + SHA1_LEN * 2 {
            return Err(corrupt("truncated v2 fanout table"));
        }
        let mut prev = 0_u32;
        for i in 0..256 {
            let count = read_u32_be(bytes, fanout_start + i * 4)
                .ok_or_else(|| corrupt("truncated v2 fanout entry"))?;
            if count < prev {
                return Err(corrupt("non-monotonic v2 fanout table"));
            }
            prev = count;
        }
        let count = prev as usize;
        let oids_start = fanout_end;
        let crcs_start = oids_start
            .checked_add(
                count
                    .checked_mul(SHA1_LEN)
                    .ok_or_else(|| corrupt("oid count overflow"))?,
            )
            .ok_or_else(|| corrupt("oid table overflow"))?;
        let off32_start = crcs_start
            .checked_add(
                count
                    .checked_mul(4)
                    .ok_or_else(|| corrupt("crc table overflow"))?,
            )
            .ok_or_else(|| corrupt("crc table overflow"))?;
        let off64_start = off32_start
            .checked_add(
                count
                    .checked_mul(4)
                    .ok_or_else(|| corrupt("offset table overflow"))?,
            )
            .ok_or_else(|| corrupt("offset table overflow"))?;
        let trailer_start = bytes
            .len()
            .checked_sub(SHA1_LEN * 2)
            .ok_or_else(|| corrupt("missing trailer"))?;
        if off64_start > trailer_start {
            return Err(corrupt("truncated v2 tables"));
        }
        let large_bytes_len = trailer_start - off64_start;
        if large_bytes_len % 8 != 0 {
            return Err(corrupt("misaligned v2 64-bit offset table"));
        }
        let large_count = large_bytes_len / 8;

        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let oid_slice = bytes
                .get(oids_start + i * SHA1_LEN..oids_start + (i + 1) * SHA1_LEN)
                .ok_or_else(|| corrupt("truncated v2 oid entry"))?;
            let oid: [u8; SHA1_LEN] = oid_slice
                .try_into()
                .map_err(|_| corrupt("invalid v2 oid length"))?;
            let raw_off = read_u32_be(bytes, off32_start + i * 4)
                .ok_or_else(|| corrupt("truncated v2 offset entry"))?;
            let offset = if (raw_off & 0x8000_0000) != 0 {
                let loff_idx = (raw_off & 0x7fff_ffff) as usize;
                if loff_idx >= large_count {
                    return Err(corrupt("out-of-bounds 64-bit offset index"));
                }
                read_u64_be(bytes, off64_start + loff_idx * 8)
                    .ok_or_else(|| corrupt("truncated 64-bit offset entry"))?
            } else {
                u64::from(raw_off)
            };
            entries.push((oid, offset));
        }
        Ok(entries)
    } else {
        // Pack index v1: 256-entry fanout table, then N * (4-byte offset + 20-byte OID),
        // then 20-byte pack checksum + 20-byte index checksum.
        let fanout_end: usize = 256 * 4;
        let mut prev = 0_u32;
        for i in 0..256 {
            let count =
                read_u32_be(bytes, i * 4).ok_or_else(|| corrupt("truncated v1 fanout entry"))?;
            if count < prev {
                return Err(corrupt("non-monotonic v1 fanout table"));
            }
            prev = count;
        }
        let count = prev as usize;
        let expected_len = fanout_end
            .checked_add(
                count
                    .checked_mul(4 + SHA1_LEN)
                    .ok_or_else(|| corrupt("v1 entry overflow"))?,
            )
            .and_then(|n| n.checked_add(SHA1_LEN * 2))
            .ok_or_else(|| corrupt("v1 size overflow"))?;
        if bytes.len() != expected_len {
            return Err(corrupt("v1 file length does not match fanout count"));
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let entry_off = fanout_end + i * (4 + SHA1_LEN);
            let offset = u64::from(
                read_u32_be(bytes, entry_off)
                    .ok_or_else(|| corrupt("truncated v1 offset entry"))?,
            );
            let oid_slice = bytes
                .get(entry_off + 4..entry_off + 4 + SHA1_LEN)
                .ok_or_else(|| corrupt("truncated v1 oid entry"))?;
            let oid: [u8; SHA1_LEN] = oid_slice
                .try_into()
                .map_err(|_| corrupt("invalid v1 oid length"))?;
            entries.push((oid, offset));
        }
        Ok(entries)
    }
}

#[cfg(not(unix))]
fn parse_sha1_idx(path: &Path) -> CliResult<Vec<([u8; SHA1_LEN], u64)>> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        CliError::fatal(format!(
            "failed to inspect pack index '{}': {e}",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CliError::fatal(format!(
            "refusing non-regular or symlink pack index '{}'",
            path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    let bytes = fs::read(path).map_err(|e| {
        CliError::fatal(format!(
            "failed to read pack index '{}': {e}",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    parse_sha1_idx_bytes(&bytes, &path.display().to_string())
}

#[cfg(unix)]
fn list_idx_names_pinned(pack_dir: &Path, dir_file: &fs::File) -> CliResult<Vec<String>> {
    use std::{
        ffi::{CStr, CString},
        os::unix::io::AsRawFd,
    };

    let dir_fd = dir_file.as_raw_fd();
    // SAFETY: `dir_fd` is a valid open directory fd; dup for `fdopendir`.
    let dup_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(CliError::fatal(format!(
            "failed to duplicate pinned pack directory '{}': {err}",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    // SAFETY: `dup_fd` is owned here; `fdopendir` takes ownership on success.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: `fdopendir` failed so we still own `dup_fd`.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(CliError::fatal(format!(
            "failed to list pinned pack directory '{}': {err}",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }

    let mut idx_names: Vec<String> = Vec::new();
    let mut read_err: Option<std::io::Error> = None;
    let mut symlink_hit: Option<String> = None;
    loop {
        #[cfg(target_os = "linux")]
        // SAFETY: clear thread-local errno before readdir.
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        // SAFETY: clear thread-local errno before readdir.
        unsafe {
            *libc::__error() = 0;
        }
        // SAFETY: `dirp` is a valid open `DIR*`.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                read_err = Some(err);
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is NUL-terminated.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let Ok(name) = c_name.to_str() else {
            continue;
        };
        if !name.ends_with(".idx") {
            continue;
        }
        let Ok(c_owned) = CString::new(name) else {
            continue;
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir_fd` and `c_owned` are valid; `AT_SYMLINK_NOFOLLOW` never follows symlinks.
        let rc =
            unsafe { libc::fstatat(dir_fd, c_owned.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                continue;
            }
            read_err = Some(err);
            break;
        }
        let ftype = st.st_mode & libc::S_IFMT;
        if ftype == libc::S_IFLNK {
            symlink_hit = Some(name.to_string());
            break;
        }
        if ftype == libc::S_IFREG {
            idx_names.push(name.to_string());
        }
    }
    // SAFETY: `dirp` is a valid open `DIR*`.
    unsafe {
        libc::closedir(dirp);
    }

    if let Some(name) = symlink_hit {
        return Err(CliError::fatal(format!(
            "refusing symlink pack index '{}'",
            pack_dir.join(name).display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    if let Some(err) = read_err {
        return Err(CliError::fatal(format!(
            "failed to read pinned pack directory '{}': {err}",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    Ok(idx_names)
}

#[cfg(unix)]
fn parse_sha1_idx_pinned(
    pack_dir: &Path,
    dir_file: &fs::File,
    idx_name: &str,
) -> CliResult<Vec<([u8; SHA1_LEN], u64)>> {
    use std::{
        ffi::CString,
        io::Read,
        os::unix::io::{AsRawFd, FromRawFd},
    };
    let c_name = CString::new(idx_name).map_err(|_| {
        CliError::fatal(format!("invalid pack index name '{idx_name}'"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    let dir_fd = dir_file.as_raw_fd();
    // SAFETY: `dir_fd` is pinned to `objects/pack`; `O_NOFOLLOW | O_NONBLOCK`
    // atomically refuses symlinks and prevents blocking if a FIFO was swapped in.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        let code = if err.raw_os_error() == Some(libc::ELOOP) {
            StableErrorCode::RepoCorrupt
        } else {
            StableErrorCode::IoReadFailed
        };
        return Err(CliError::fatal(format!(
            "failed to open pack index '{}': {err}",
            pack_dir.join(idx_name).display()
        ))
        .with_stable_code(code)
        .with_exit_code(128));
    }
    // SAFETY: `fd` was returned by `openat` and is uniquely owned here.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| {
        CliError::fatal(format!(
            "failed to stat pack index '{}': {e}",
            pack_dir.join(idx_name).display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if !meta.is_file() {
        return Err(CliError::fatal(format!(
            "refusing non-regular pack index '{}'",
            pack_dir.join(idx_name).display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| {
        CliError::fatal(format!(
            "failed to read pack index '{}': {e}",
            pack_dir.join(idx_name).display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    parse_sha1_idx_bytes(&bytes, &pack_dir.join(idx_name).display().to_string())
}

fn validate_and_pin_pack_dir(objects_dir: &Path) -> CliResult<(PathBuf, Option<fs::File>)> {
    let canonical_objects = fs::canonicalize(objects_dir).map_err(|e| {
        CliError::fatal(format!(
            "cannot resolve objects directory '{}': {e}",
            objects_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let pack_dir = canonical_objects.join("pack");
    let meta = fs::symlink_metadata(&pack_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CliError::fatal(format!(
                "pack directory '{}' does not exist",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_exit_code(128)
        } else {
            CliError::fatal(format!(
                "failed to inspect pack directory '{}': {e}",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CliError::fatal(format!(
            "refusing non-directory or symlink pack directory '{}'",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    let canonical_pack = fs::canonicalize(&pack_dir).map_err(|e| {
        CliError::fatal(format!(
            "cannot resolve pack directory '{}': {e}",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if canonical_pack != canonical_objects.join("pack") {
        return Err(CliError::fatal(format!(
            "pack directory '{}' escapes objects directory '{}'",
            canonical_pack.display(),
            canonical_objects.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }

    #[cfg(unix)]
    let pinned_dir = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let dir_handle = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&canonical_pack)
            .map_err(|e| {
                CliError::fatal(format!(
                    "failed to pin pack directory '{}': {e}",
                    canonical_pack.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128)
            })?;
        let handle_meta = dir_handle.metadata().map_err(|e| {
            CliError::fatal(format!(
                "failed to stat pinned pack directory '{}': {e}",
                canonical_pack.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if handle_meta.dev() != meta.dev() || handle_meta.ino() != meta.ino() {
            return Err(CliError::fatal(format!(
                "pack directory '{}' changed while pinning",
                canonical_pack.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128));
        }
        Some(dir_handle)
    };
    #[cfg(not(unix))]
    let pinned_dir: Option<fs::File> = None;

    Ok((canonical_pack, pinned_dir))
}

fn write_midx(objects_dir: &Path) -> CliResult<()> {
    let (pack_dir, pinned_pack_dir) = validate_and_pin_pack_dir(objects_dir)?;

    #[cfg(unix)]
    let mut idx_names: Vec<String> = {
        let dir_file = pinned_pack_dir.as_ref().ok_or_else(|| {
            CliError::fatal("missing pinned pack directory descriptor")
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128)
        })?;
        list_idx_names_pinned(&pack_dir, dir_file)?
    };
    #[cfg(not(unix))]
    let mut idx_names: Vec<String> = {
        let mut names = Vec::new();
        let read_dir = fs::read_dir(&pack_dir).map_err(|e| {
            CliError::fatal(format!(
                "failed to list pack directory '{}': {e}",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        for entry in read_dir {
            let entry = entry.map_err(|e| {
                CliError::fatal(format!("failed to read pack directory entry: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.ends_with(".idx") {
                continue;
            }
            let ft = entry.file_type().map_err(|e| {
                CliError::fatal(format!("failed to inspect pack index '{name}': {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if ft.is_symlink() {
                return Err(CliError::fatal(format!(
                    "refusing symlink pack index '{}'",
                    entry.path().display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
            if ft.is_file() {
                names.push(name.to_string());
            }
        }
        names
    };

    if idx_names.is_empty() {
        return Err(CliError::fatal(format!(
            "no pack index files found in '{}'",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::RepoStateInvalid)
        .with_exit_code(128));
    }

    // MIDX requires pack names in strictly ascending lexicographical byte order.
    idx_names.sort();
    let pack_count = u32::try_from(idx_names.len()).map_err(|_| {
        CliError::fatal("too many pack files for MIDX v1")
            .with_stable_code(StableErrorCode::RepoStateInvalid)
    })?;

    // Collect (oid -> (pack_int_id, offset)) in strictly sorted OID order.
    let mut object_map: BTreeMap<[u8; SHA1_LEN], (u32, u64)> = BTreeMap::new();
    for (pack_int_id, idx_name) in idx_names.iter().enumerate() {
        #[cfg(unix)]
        let entries = {
            let dir_file = pinned_pack_dir.as_ref().ok_or_else(|| {
                CliError::fatal("missing pinned pack directory descriptor")
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)
            })?;
            parse_sha1_idx_pinned(&pack_dir, dir_file, idx_name)?
        };
        #[cfg(not(unix))]
        let entries = {
            let idx_path = pack_dir.join(idx_name);
            parse_sha1_idx(&idx_path)?
        };
        let pack_id = pack_int_id as u32;
        for (oid, offset) in entries {
            object_map.entry(oid).or_insert((pack_id, offset));
        }
    }

    let midx_bytes = encode_midx_v1(&idx_names, pack_count, &object_map)?;
    publish_midx_bytes(&pack_dir, pinned_pack_dir.as_ref(), &midx_bytes)?;

    Ok(())
}

fn publish_midx_bytes(
    pack_dir: &Path,
    pinned_pack_dir: Option<&fs::File>,
    midx_bytes: &[u8],
) -> CliResult<()> {
    #[cfg(unix)]
    if let Some(dir_file) = pinned_pack_dir {
        use std::{
            ffi::CString,
            os::unix::io::{AsRawFd, FromRawFd},
        };
        let dir_fd = dir_file.as_raw_fd();
        let pid = std::process::id();
        let mut created: Option<(CString, fs::File)> = None;
        for attempt in 0..64u32 {
            let name = format!(".tmp-midx-{pid}-{attempt}");
            let c_name = CString::new(name).map_err(|e| {
                CliError::fatal(format!("invalid temporary MIDX name: {e}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            // SAFETY: `dir_fd` is a valid open directory fd and `c_name` is a valid NUL-terminated path component.
            let fd = unsafe {
                libc::openat(
                    dir_fd,
                    c_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o644,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` was just returned by `openat` and is uniquely owned here.
                let file = unsafe { fs::File::from_raw_fd(fd) };
                created = Some((c_name, file));
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(CliError::fatal(format!(
                "failed to create temporary multi-pack-index in '{}': {err}",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        let Some((c_tmp, mut tmp_file)) = created else {
            return Err(CliError::fatal(format!(
                "failed to allocate unique temporary multi-pack-index in '{}'",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        };
        let write_res = tmp_file
            .write_all(midx_bytes)
            .and_then(|()| tmp_file.sync_all());
        drop(tmp_file);
        if let Err(e) = write_res {
            // SAFETY: `dir_fd` and `c_tmp` are valid; best-effort cleanup of our temp file.
            unsafe {
                libc::unlinkat(dir_fd, c_tmp.as_ptr(), 0);
            }
            return Err(
                CliError::fatal(format!("failed to write multi-pack-index: {e}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
        let c_dest = CString::new("multi-pack-index").map_err(|e| {
            CliError::fatal(format!("invalid MIDX destination name: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        // SAFETY: `dir_fd` is pinned to `objects/pack`; both names are valid single-component CStrings.
        let rc = unsafe { libc::renameat(dir_fd, c_tmp.as_ptr(), dir_fd, c_dest.as_ptr()) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: `dir_fd` and `c_tmp` are valid; remove orphaned temp file on rename failure.
            unsafe {
                libc::unlinkat(dir_fd, c_tmp.as_ptr(), 0);
            }
            return Err(CliError::fatal(format!(
                "failed to publish '{}': {err}",
                pack_dir.join("multi-pack-index").display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        return Ok(());
    }

    let _ = pinned_pack_dir;
    let mut tmp = tempfile::NamedTempFile::new_in(pack_dir).map_err(|e| {
        CliError::fatal(format!(
            "failed to create temporary multi-pack-index in '{}': {e}",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    tmp.write_all(midx_bytes).map_err(|e| {
        CliError::fatal(format!("failed to write multi-pack-index: {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    tmp.as_file().sync_all().map_err(|e| {
        CliError::fatal(format!("failed to sync multi-pack-index: {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let dest = pack_dir.join("multi-pack-index");
    tmp.persist(&dest).map_err(|e| {
        CliError::fatal(format!(
            "failed to publish '{}': {}",
            dest.display(),
            e.error
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    Ok(())
}

fn encode_midx_v1(
    idx_names: &[String],
    pack_count: u32,
    object_map: &BTreeMap<[u8; SHA1_LEN], (u32, u64)>,
) -> CliResult<Vec<u8>> {
    // 1. PNAM chunk: NUL-terminated pack .idx basenames padded to a 4-byte boundary.
    let mut pnam = Vec::new();
    for name in idx_names {
        pnam.extend_from_slice(name.as_bytes());
        pnam.push(0);
    }
    while pnam.len() % 4 != 0 {
        pnam.push(0);
    }

    // 2. OIDF chunk: 256 * 4-byte BE cumulative counts.
    let mut fanout = [0_u32; 256];
    for oid in object_map.keys() {
        let first = oid[0] as usize;
        for slot in &mut fanout[first..] {
            *slot = slot.checked_add(1).ok_or_else(|| {
                CliError::fatal("object count overflow while encoding MIDX")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?;
        }
    }
    let mut oidf = Vec::with_capacity(256 * 4);
    for count in fanout {
        oidf.write_u32::<BigEndian>(count).map_err(|e| {
            CliError::fatal(format!("failed to encode OIDF chunk: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    // 3. OIDL, OOFF, and optional LOFF chunks.
    let mut oidl = Vec::with_capacity(object_map.len() * SHA1_LEN);
    let mut ooff = Vec::with_capacity(object_map.len() * 8);
    let mut loff_values: Vec<u64> = Vec::new();
    for (oid, (pack_id, offset)) in object_map {
        oidl.extend_from_slice(oid);
        ooff.write_u32::<BigEndian>(*pack_id).map_err(|e| {
            CliError::fatal(format!("failed to encode OOFF pack id: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        if *offset >= 0x8000_0000 {
            let loff_idx = u32::try_from(loff_values.len()).map_err(|_| {
                CliError::fatal("large offset count overflow while encoding MIDX")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?;
            loff_values.push(*offset);
            ooff.write_u32::<BigEndian>(0x8000_0000_u32 | loff_idx)
                .map_err(|e| {
                    CliError::fatal(format!("failed to encode OOFF large offset index: {e}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
        } else {
            ooff.write_u32::<BigEndian>(*offset as u32).map_err(|e| {
                CliError::fatal(format!("failed to encode OOFF offset: {e}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
    }

    let mut loff = Vec::with_capacity(loff_values.len() * 8);
    for off in loff_values {
        loff.write_u64::<BigEndian>(off).map_err(|e| {
            CliError::fatal(format!("failed to encode LOFF offset: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    let mut chunks: Vec<(&[u8; 4], &[u8])> = vec![
        (CHUNK_PNAM, &pnam),
        (CHUNK_OIDF, &oidf),
        (CHUNK_OIDL, &oidl),
        (CHUNK_OOFF, &ooff),
    ];
    if !loff.is_empty() {
        chunks.push((CHUNK_LOFF, &loff));
    }

    let chunk_count = chunks.len() as u8;
    let header_len = 12_u64;
    let toc_len = ((chunks.len() + 1) * 12) as u64;
    let mut next_offset = header_len + toc_len;

    let mut out = Vec::new();
    // 12-byte header.
    out.extend_from_slice(MIDX_SIGNATURE);
    out.push(MIDX_VERSION);
    out.push(MIDX_HASH_VERSION_SHA1);
    out.push(chunk_count);
    out.push(0); // number of base MIDX files
    out.write_u32::<BigEndian>(pack_count).map_err(|e| {
        CliError::fatal(format!("failed to encode MIDX pack count: {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Chunk lookup table + terminator.
    for (chunk_id, data) in &chunks {
        out.extend_from_slice(*chunk_id);
        out.write_u64::<BigEndian>(next_offset).map_err(|e| {
            CliError::fatal(format!("failed to encode MIDX chunk offset: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        next_offset += data.len() as u64;
    }
    out.extend_from_slice(&[0_u8; 4]);
    out.write_u64::<BigEndian>(next_offset).map_err(|e| {
        CliError::fatal(format!("failed to encode MIDX terminator offset: {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Chunk payloads.
    for (_, data) in &chunks {
        out.extend_from_slice(data);
    }

    // Trailing 20-byte SHA-1 checksum over all preceding bytes.
    let checksum: [u8; SHA1_LEN] = Sha1::digest(&out).into();
    out.extend_from_slice(&checksum);

    Ok(out)
}
