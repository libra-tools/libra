use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, BufReader, BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use byteorder::{BigEndian, WriteBytesExt};
use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::{
        metadata::{EntryMeta, MetaAttached},
        pack::{
            Pack,
            entry::Entry,
            pack_index::{IdxBuilder, IndexEntry},
        },
    },
};
pub use index_pack_v1::build_index_v1;
pub use index_pack_v2::build_index_v2;
use serde::Serialize;
use sha1::{Digest, Sha1};

use crate::{
    command::{
        index_pack_support::{
            format_io_error, index_pack_error, index_write_error, keep_file_path, lock_state,
            record_first_pack_error, take_arc_mutex, write_keep_file,
        },
        index_pack_v1, index_pack_v2,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
    },
};

const INDEX_PACK_EXAMPLES: &str = "\
EXAMPLES:
    libra index-pack pack-123.pack                  Build pack-123.idx alongside the .pack
    libra index-pack --keep pack-123.pack           Build an idx and empty pack-123.keep
    libra index-pack --keep=message pack-123.pack   Build an idx and write message to .keep
    libra index-pack --stdin -o pack-123.idx        Read pack bytes from stdin
    libra index-pack --progress pack-123.pack       Accept Git-style progress request
    libra index-pack --no-progress pack-123.pack    Accept Git-style progress suppression
    libra index-pack pack-123.pack -o pack-123.idx  Write the index to a specific path
    libra index-pack pack-123.pack --json           Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = INDEX_PACK_EXAMPLES)]
pub struct IndexPackArgs {
    #[arg(help = "Pack file path", required_unless_present = "stdin")]
    pub pack_file: Option<String>,

    #[arg(
        short = 'o',
        help = "Output index file path. Defaults to replacing .pack with .idx"
    )]
    pub index_file: Option<String>,

    #[arg(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        value_name = "MSG",
        help = "Write a .keep file beside the pack, optionally containing MSG"
    )]
    pub keep: Option<String>,

    #[arg(long, help = "Force pack index version 1 or 2")]
    pub index_version: Option<u8>,

    #[arg(long, help = "Read pack data from standard input; requires -o")]
    pub stdin: bool,

    #[arg(
        long = "fix-thin",
        help = "Complete a thin pack read from --stdin by resolving external delta bases \
                from the local object store and appending them to the pack"
    )]
    pub fix_thin: bool,
}

#[derive(Debug, Clone, Serialize)]
struct IndexPackOutput {
    pack_file: String,
    index_file: String,
    index_version: u8,
    keep_file: Option<String>,
}

pub fn execute(args: IndexPackArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()) {
        err.print_stderr();
    }
}

pub fn execute_safe(args: IndexPackArgs, output: &OutputConfig) -> CliResult<()> {
    let IndexPackArgs {
        pack_file,
        index_file,
        keep,
        index_version,
        stdin,
        fix_thin,
    } = args;

    if fix_thin && !stdin {
        return Err(
            CliError::fatal("the option '--fix-thin' requires '--stdin'")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }

    let index_file = match index_file {
        Some(index_file) => index_file,
        None if stdin => {
            return Err(
                CliError::fatal("index-pack --stdin requires -o <INDEX_FILE>")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        None => {
            let Some(pack_file) = pack_file.as_deref() else {
                return Err(
                    CliError::fatal("pack-file is required unless --stdin is used")
                        .with_stable_code(StableErrorCode::CliInvalidArguments),
                );
            };
            if !pack_file.ends_with(".pack") {
                return Err(CliError::fatal("pack-file does not end with '.pack'")
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            pack_file.replace(".pack", ".idx")
        }
    };

    let pack_file = if stdin {
        if pack_file.is_some() {
            return Err(
                CliError::fatal("index-pack --stdin cannot be combined with <PACK_FILE>")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        derive_stdin_pack_file(&index_file)
    } else {
        pack_file.ok_or_else(|| {
            CliError::fatal("pack-file is required unless --stdin is used")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })
    }?;

    if index_file == pack_file {
        return Err(
            CliError::fatal("pack-file and index-file are the same file")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let keep_path = keep.as_ref().map(|_| keep_file_path(&pack_file));
    if keep_path.as_ref() == Some(&std::path::PathBuf::from(&index_file)) {
        return Err(
            CliError::fatal("keep-file and index-file are the same file")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    let keep_file = keep_path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());

    if stdin {
        read_stdin_to_pack_file(&pack_file)?;
    }

    let hash_kind = git_internal::hash::get_hash_kind();
    if fix_thin {
        let storage = crate::utils::util::try_objects_storage().ok();
        if let Err(err) = libra_core::internal::index_pack::complete_thin_pack_file(
            &pack_file,
            storage.as_ref(),
            hash_kind,
        ) {
            let _ = std::fs::remove_file(&pack_file);
            return Err(index_pack_error(err).with_exit_code(128));
        }
    }

    std::fs::File::open(&pack_file).map_err(|e| {
        CliError::fatal(format!(
            "could not open '{}' for reading: {}",
            pack_file,
            format_io_error(&e)
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let index_version = match index_version {
        Some(1) => {
            build_index_v1(&pack_file, &index_file).map_err(index_pack_error)?;
            1
        }
        Some(2) => {
            build_index_v2(&pack_file, &index_file).map_err(index_pack_error)?;
            2
        }
        Some(_) => {
            return Err(CliError::fatal("unsupported index version")
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        None => {
            if crate::internal::object_format::pack_index_is_v2(hash_kind) {
                build_index_v2(&pack_file, &index_file).map_err(index_pack_error)?;
                2
            } else {
                build_index_v1(&pack_file, &index_file).map_err(index_pack_error)?;
                1
            }
        }
    };

    if let (Some(keep_file), Some(message)) = (keep_file.as_deref(), keep.as_deref()) {
        write_keep_file(keep_file, message)?;
    }

    let result = IndexPackOutput {
        pack_file,
        index_file,
        index_version,
        keep_file,
    };

    if output.is_json() {
        emit_json_data("index-pack", &result, output)?;
    } else if !output.quiet {
        println!("{}", result.index_file);
    }

    Ok(())
}

fn derive_stdin_pack_file(index_file: &str) -> CliResult<String> {
    let pack_file = PathBuf::from(index_file).with_extension("pack");
    if pack_file.as_os_str().is_empty() {
        return Err(
            CliError::fatal("index-pack --stdin requires a valid -o <INDEX_FILE> path")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    Ok(pack_file.to_string_lossy().into_owned())
}

fn read_stdin_to_pack_file(pack_file: &str) -> CliResult<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(pack_file)
        .map_err(|e| {
            CliError::fatal(format!(
                "could not create derived pack file '{}' for writing: {}",
                pack_file,
                format_io_error(&e)
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    io::copy(&mut io::stdin().lock(), &mut file).map_err(|e| {
        CliError::fatal(format!(
            "could not read pack data from stdin into '{}': {}",
            pack_file,
            format_io_error(&e)
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    file.flush().map_err(|e| {
        CliError::fatal(format!(
            "could not flush derived pack file '{}': {}",
            pack_file,
            format_io_error(&e)
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

/// Build a Git pack index directly from an already-opened pack file handle into
/// an already-opened index file handle without reopening either file by path.
///
/// Selects v2 when `pack_index_is_v2(hash_kind)` holds (SHA-256 / BLAKE3) and
/// v1 otherwise (SHA-1), matching [`build_index_v2`] and [`build_index_v1`].
pub(crate) fn build_index_to_file(
    pack_file: &fs::File,
    index_file: &mut fs::File,
    scratch_parent_dir: &Path,
    hash_kind: HashKind,
) -> Result<(), GitError> {
    if crate::internal::object_format::pack_index_is_v2(hash_kind) {
        build_index_v2_to_file(pack_file, index_file, scratch_parent_dir, hash_kind)
    } else {
        build_index_v1_to_file(pack_file, index_file, scratch_parent_dir)
    }
}

/// Build a Git pack index v1 file directly from an already-opened SHA-1 pack
/// handle into an already-opened index handle, never reopening either by path.
pub(crate) fn build_index_v1_to_file(
    pack_file: &fs::File,
    index_file: &mut fs::File,
    scratch_parent_dir: &Path,
) -> Result<(), GitError> {
    let tmp_dir = tempfile::Builder::new()
        .prefix(".tmp_idx_")
        .tempdir_in(scratch_parent_dir)?;

    let mut pack_handle = pack_file.try_clone()?;
    pack_handle.seek(SeekFrom::Start(0))?;
    let mut pack_reader = BufReader::new(pack_handle);

    let obj_map = Arc::new(Mutex::new(BTreeMap::new()));
    let obj_map_c = obj_map.clone();
    let err = Arc::new(Mutex::new(None));
    let err_c = err.clone();
    let mut pack = Pack::new_with_hash_kind(
        HashKind::Sha1,
        Some(8),
        Some(1024 * 1024 * 1024),
        Some(tmp_dir.path().to_path_buf()),
        true,
    );
    pack.decode(
        &mut pack_reader,
        move |meta_entry: MetaAttached<Entry, EntryMeta>| {
            let hash_key = meta_entry.inner.hash;
            let Some(offset) = meta_entry.meta.pack_offset else {
                record_first_pack_error(
                    &err_c,
                    GitError::ConversionError(
                        "missing pack offset while building version 1 index".to_string(),
                    ),
                );
                return;
            };
            match obj_map_c.lock() {
                Ok(mut guard) => {
                    guard.insert(hash_key, offset);
                }
                Err(_) => record_first_pack_error(
                    &err_c,
                    GitError::PackEncodeError("index entry map mutex poisoned".to_string()),
                ),
            }
        },
        None::<fn(ObjectHash)>,
    )?;
    if let Some(err) = lock_state(&err, "index-pack error slot")?.take() {
        return Err(err);
    }

    let obj_map = take_arc_mutex(obj_map, "index entry map")?;
    index_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| index_write_error("rewinding output file", e))?;
    index_file
        .set_len(0)
        .map_err(|e| index_write_error("truncating output file", e))?;

    let mut writer = BufWriter::new(&mut *index_file);
    let mut index_hash = Sha1::new();

    let mut fan_out = Vec::with_capacity(256 * 4);
    let mut i: u8 = 0;
    let mut cnt: u32 = 0;
    for hash in obj_map.keys() {
        let first_byte = hash.as_ref()[0];
        while first_byte > i {
            fan_out.write_u32::<BigEndian>(cnt)?;
            i += 1;
        }
        cnt += 1;
    }
    loop {
        fan_out.write_u32::<BigEndian>(cnt)?;
        if i == 255 {
            break;
        }
        i += 1;
    }
    index_hash.update(&fan_out);
    writer
        .write_all(&fan_out)
        .map_err(|e| index_write_error("writing fan-out table", e))?;

    for (hash, offset) in obj_map {
        let offset_u32 = u32::try_from(offset).map_err(|_| {
            GitError::InvalidPackFile(format!(
                "pack offset {offset} exceeds 32-bit limit for index version 1"
            ))
        })?;
        let mut entry_buf = [0u8; 24];
        entry_buf[..4].copy_from_slice(&offset_u32.to_be_bytes());
        entry_buf[4..].copy_from_slice(hash.as_ref());
        index_hash.update(entry_buf);
        writer
            .write_all(&entry_buf)
            .map_err(|e| index_write_error("writing object offsets", e))?;
    }

    index_hash.update(pack.signature.as_ref());
    writer
        .write_all(pack.signature.as_ref())
        .map_err(|e| index_write_error("writing pack checksum", e))?;
    let final_digest: [u8; 20] = index_hash.finalize().into();
    writer
        .write_all(&final_digest)
        .map_err(|e| index_write_error("writing index checksum", e))?;
    writer
        .flush()
        .map_err(|e| index_write_error("flushing index file", e))?;
    Ok(())
}

async fn write_idx_v2_to_handle(
    index_file: fs::File,
    idx_entries: Vec<IndexEntry>,
    pack_hash: ObjectHash,
) -> Result<(), GitError> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1024);
    let mut builder = IdxBuilder::new(idx_entries.len(), tx, pack_hash);
    let mut idx_file = tokio::fs::File::from_std(index_file);
    let writer = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;

        while let Some(chunk) = rx.recv().await {
            idx_file
                .write_all(&chunk)
                .await
                .map_err(|e| index_write_error("writing index data", e))?;
        }
        idx_file
            .flush()
            .await
            .map_err(|e| index_write_error("flushing index file", e))?;
        Ok::<(), GitError>(())
    });

    builder.write_idx(idx_entries).await?;
    let writer_result = writer
        .await
        .map_err(|e| GitError::PackEncodeError(format!("idx writer task join error: {e}")))?;
    writer_result?;
    Ok(())
}

fn write_idx_v2_sync_to_handle(
    index_file: fs::File,
    idx_entries: Vec<IndexEntry>,
    pack_hash: ObjectHash,
) -> Result<(), GitError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(write_idx_v2_to_handle(index_file, idx_entries, pack_hash))
}

/// Build a Git pack index v2 file directly from an already-opened pack handle
/// into an already-opened index handle, never reopening either by path.
pub(crate) fn build_index_v2_to_file(
    pack_file: &fs::File,
    index_file: &mut fs::File,
    scratch_parent_dir: &Path,
    hash_kind: HashKind,
) -> Result<(), GitError> {
    let tmp_dir = tempfile::Builder::new()
        .prefix(".tmp_idx_")
        .tempdir_in(scratch_parent_dir)?;

    let mut pack_handle = pack_file.try_clone()?;
    pack_handle.seek(SeekFrom::Start(0))?;
    let mut pack_reader = BufReader::new(pack_handle);

    let idx_entries = Arc::new(Mutex::new(Vec::new()));
    let idx_entries_c = idx_entries.clone();
    let err = Arc::new(Mutex::new(None));
    let err_c = err.clone();

    let mut pack = Pack::new_with_hash_kind(
        hash_kind,
        Some(8),
        Some(1024 * 1024 * 1024),
        Some(tmp_dir.path().to_path_buf()),
        true,
    );
    pack.decode(
        &mut pack_reader,
        move |meta_entry: MetaAttached<Entry, EntryMeta>| match IndexEntry::try_from(&meta_entry) {
            Ok(entry) => match idx_entries_c.lock() {
                Ok(mut guard) => guard.push(entry),
                Err(_) => record_first_pack_error(
                    &err_c,
                    GitError::PackEncodeError("index entry buffer mutex poisoned".to_string()),
                ),
            },
            Err(e) => record_first_pack_error(&err_c, e),
        },
        None::<fn(ObjectHash)>,
    )?;
    if let Some(err) = lock_state(&err, "index-pack error slot")?.take() {
        return Err(err);
    }

    let idx_entries = take_arc_mutex(idx_entries, "index entry buffer")?;
    if idx_entries.len() != pack.number {
        return Err(GitError::ConversionError(format!(
            "decoded entries count {} != pack number {}",
            idx_entries.len(),
            pack.number
        )));
    }

    index_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| index_write_error("rewinding output file", e))?;
    index_file
        .set_len(0)
        .map_err(|e| index_write_error("truncating output file", e))?;
    let out_handle = index_file
        .try_clone()
        .map_err(|e| index_write_error("cloning output file handle", e))?;
    let pack_hash = pack.signature;

    if tokio::runtime::Handle::try_current().is_ok() {
        let handle = std::thread::spawn(move || {
            write_idx_v2_sync_to_handle(out_handle, idx_entries, pack_hash)
        });
        handle
            .join()
            .map_err(|_| GitError::PackEncodeError("idx writer thread panicked".to_string()))??;
    } else {
        write_idx_v2_sync_to_handle(out_handle, idx_entries, pack_hash)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use git_internal::{
        hash::set_hash_kind_for_test,
        internal::{object::blob::Blob, pack::encode::PackEncoder},
    };
    use serial_test::serial;

    use super::*;

    fn encode_test_pack(kind: HashKind) -> Vec<u8> {
        let blob_a = Blob::from_content("alpha payload for handle-based index-pack");
        let blob_b = Blob::from_content("beta payload for handle-based index-pack");
        let entries = vec![
            MetaAttached {
                inner: Entry::from(blob_a),
                meta: EntryMeta::new(),
            },
            MetaAttached {
                inner: Entry::from(blob_b),
                meta: EntryMeta::new(),
            },
        ];

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");
        rt.block_on(async {
            let (entry_tx, entry_rx) = tokio::sync::mpsc::channel(8);
            let (pack_tx, mut pack_rx) = tokio::sync::mpsc::channel(8);
            let mut encoder = PackEncoder::new(entries.len(), 0, pack_tx);
            let producer = tokio::spawn(async move {
                for entry in entries {
                    entry_tx.send(entry).await.expect("send pack entry");
                }
            });
            let collector = tokio::spawn(async move {
                let mut out = Vec::new();
                while let Some(chunk) = pack_rx.recv().await {
                    out.extend_from_slice(&chunk);
                }
                out
            });
            encoder.encode(entry_rx).await.expect("encode test pack");
            producer.await.expect("join producer");
            let pack_bytes = collector.await.expect("join collector");
            assert_eq!(git_internal::hash::get_hash_kind(), kind);
            pack_bytes
        })
    }

    #[test]
    #[serial(hash_kind)]
    fn handle_based_index_v1_matches_path_builder_without_paths() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let dir = tempfile::tempdir().expect("create tempdir");
        let pack_bytes = encode_test_pack(HashKind::Sha1);

        let pack_path = dir.path().join("ref.pack");
        let ref_idx_path = dir.path().join("ref.idx");
        fs::write(&pack_path, &pack_bytes).expect("write reference pack");
        build_index_v1(
            pack_path.to_str().expect("utf-8 pack path"),
            ref_idx_path.to_str().expect("utf-8 idx path"),
        )
        .expect("build path-based v1 index");
        let expected = fs::read(&ref_idx_path).expect("read reference v1 index");

        // Use unnamed (unlinked on Unix) tempfiles: proves neither handle is reopened by path.
        let mut unnamed_pack = tempfile::tempfile_in(dir.path()).expect("create unnamed pack");
        unnamed_pack
            .write_all(&pack_bytes)
            .expect("write unnamed pack");
        let mut unnamed_idx = tempfile::tempfile_in(dir.path()).expect("create unnamed idx");

        build_index_v1_to_file(&unnamed_pack, &mut unnamed_idx, dir.path())
            .expect("build handle-based v1 index");

        unnamed_idx
            .seek(SeekFrom::Start(0))
            .expect("rewind unnamed idx");
        let mut actual = Vec::new();
        unnamed_idx
            .read_to_end(&mut actual)
            .expect("read handle-based v1 index");
        assert_eq!(actual, expected);
    }

    #[test]
    #[serial(hash_kind)]
    fn handle_based_index_v2_matches_path_builder_for_sha1_and_sha256() {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let _guard = set_hash_kind_for_test(kind);
            let dir = tempfile::tempdir().expect("create tempdir");
            let pack_bytes = encode_test_pack(kind);

            let pack_path = dir.path().join("ref.pack");
            let ref_idx_path = dir.path().join("ref.idx");
            fs::write(&pack_path, &pack_bytes).expect("write reference pack");
            build_index_v2(
                pack_path.to_str().expect("utf-8 pack path"),
                ref_idx_path.to_str().expect("utf-8 idx path"),
            )
            .expect("build path-based v2 index");
            let expected = fs::read(&ref_idx_path).expect("read reference v2 index");

            let mut unnamed_pack = tempfile::tempfile_in(dir.path()).expect("create unnamed pack");
            unnamed_pack
                .write_all(&pack_bytes)
                .expect("write unnamed pack");
            let mut unnamed_idx = tempfile::tempfile_in(dir.path()).expect("create unnamed idx");

            build_index_v2_to_file(&unnamed_pack, &mut unnamed_idx, dir.path(), kind)
                .expect("build handle-based v2 index");

            unnamed_idx
                .seek(SeekFrom::Start(0))
                .expect("rewind unnamed idx");
            let mut actual = Vec::new();
            unnamed_idx
                .read_to_end(&mut actual)
                .expect("read handle-based v2 index");
            assert_eq!(actual, expected, "v2 index mismatch for {kind:?}");
        }
    }
}
