//! The single on-disk pack writer.
//!
//! Encodes a set of objects into a **valid** `pack-<checksum>.pack` file (plus
//! its matching `pack-<checksum>.idx`) under `objects/pack/`, using
//! `git-internal`'s [`PackEncoder`]. Every on-disk pack Libra writes — the
//! `maintenance` gc / incremental-repack tasks, the `repack` command, and the
//! hidden `pack-objects` command — goes through here so there is exactly one
//! pack encoder rather than several hand-rolled ones.
//!
//! The byte-level encoder here is also the single source of truth for the
//! local-path fetch path: `local_client` frames
//! these same bytes into a sideband fetch response (ADR-CLH-01 / issues/496),
//! so there is exactly one `PackEncoder` path and no hand-rolled body that can
//! drift or deadlock. The caller's sink differs (write a file + index vs frame
//! into a sideband stream), but no caller re-implements the pack format.
//!
//! # Correctness notes
//!
//! - The pack trailer is the checksum of the whole pack stream, computed by the
//!   encoder. Earlier hand-rolled writers hashed each object's *object id* into
//!   the trailer instead of the pack bytes, producing packs that failed
//!   `index-pack` verification; routing everything through `PackEncoder` fixes
//!   that.
//! - `PackEncoder::new_with_hash_kind` takes the repository hash kind explicitly
//!   so the trailer hasher does not depend on a Tokio worker's thread-local.

use std::{
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bytes::Bytes;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash, set_hash_kind},
    internal::{
        metadata::{EntryMeta, MetaAttached},
        object::{
            ObjectTrait, blob::Blob, commit::Commit, tag::Tag, tree::Tree, types::ObjectType,
        },
        pack::{encode::PackEncoder, entry::Entry},
    },
    utils::HashAlgorithm,
};

use crate::{
    internal::index_pack::{build_index_v1, build_index_v2},
    utils::client_storage::ClientStorage,
};

/// Git's default `pack.window` — the delta-compression window size, in objects
/// (0 disables delta compression entirely). Shared by `repack`, `gc`'s
/// aggressive mapping, and the `maintenance` pack writers (ADR-MX-09).
pub const DEFAULT_WINDOW: usize = 10;

/// Git's default `pack.depth` — the maximum delta chain depth. Validated and
/// reported by `repack`, but the upstream git-internal encoder applies its own
/// fixed chain cap (`MAX_CHAIN_LEN = 50`) regardless of the requested value
/// (ER-MX-03 upstream dependency, `docs/development/plan/issues/481.md`).
pub const DEFAULT_DEPTH: usize = 50;

/// Load one object from storage and wrap it as a pack [`Entry`].
///
/// Reads the object body and its type, then reconstructs the typed object so the
/// encoder can re-serialise it. An object whose type is not one of the four Git
/// object kinds (e.g. an OFS/REF delta placeholder) cannot be packed directly
/// and is reported as an error rather than silently dropped.
fn entry_from_storage(storage: &ClientStorage, hash: &ObjectHash) -> io::Result<Entry> {
    let data = storage
        .get(hash)
        .map_err(|error| io::Error::other(format!("read object {hash}: {error}")))?;
    let object_type = storage
        .get_object_type(hash)
        .map_err(|error| io::Error::other(format!("object type of {hash}: {error}")))?;
    let to_io = |error: GitError| io::Error::other(format!("decode object {hash}: {error}"));
    let entry = match object_type {
        ObjectType::Commit => Entry::from(Commit::from_bytes(&data, *hash).map_err(to_io)?),
        ObjectType::Tree => Entry::from(Tree::from_bytes(&data, *hash).map_err(to_io)?),
        ObjectType::Blob => Entry::from(Blob::from_bytes(&data, *hash).map_err(to_io)?),
        ObjectType::Tag => Entry::from(Tag::from_bytes(&data, *hash).map_err(to_io)?),
        other => {
            return Err(io::Error::other(format!(
                "cannot pack object {hash} of type {other:?}"
            )));
        }
    };
    Ok(entry)
}

/// Default bounded channel capacity for streaming pack encoding (≤ 1 000).
pub const STREAM_CHANNEL_CAPACITY: usize = 256;

/// Internal bounded channel capacities used by [`encode_pack_stream`].
const ENCODER_ADAPTER_CHANNEL_CAPACITY: usize = 32;
const ENCODER_OUTPUT_CHANNEL_CAPACITY: usize = 64;

/// Build a valid empty v2 pack (12-byte header + trailing checksum) for `hash_kind`.
pub(crate) fn empty_pack_bytes(hash_kind: HashKind) -> Vec<u8> {
    let mut pack = Vec::with_capacity(12 + hash_kind.size());
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2_u32.to_be_bytes());
    pack.extend_from_slice(&0_u32.to_be_bytes());
    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&pack);
    pack.extend_from_slice(hasher.finalize_object_hash().as_ref());
    pack
}

/// Encode a stream of [`Entry`] values into a bounded stream of raw pack byte
/// chunks.
///
/// The caller provides `total_objects` upfront (required by the 12-byte pack
/// header before object bytes begin) and feeds decoded entries over `entry_rx`.
/// Output chunks flow through a bounded channel, propagating backpressure all
/// the way back to the entry producer.
///
/// Error and cancellation guarantees:
/// - If `entry_rx` yields an `Err`, encoding aborts immediately and the error
///   is delivered on the returned receiver.
/// - If `entry_rx` closes early or yields more than `total_objects` entries,
///   encoding aborts and an `io::Error` is delivered.
/// - If the returned receiver is dropped early, both the adapter and encoder
///   tasks are aborted immediately, dropping `entry_rx` so the upstream
///   producer stops cleanly.
pub fn encode_pack_stream(
    mut entry_rx: tokio::sync::mpsc::Receiver<io::Result<Entry>>,
    total_objects: usize,
    hash_kind: HashKind,
    window: usize,
) -> tokio::sync::mpsc::Receiver<io::Result<Bytes>> {
    let (out_tx, out_rx) =
        tokio::sync::mpsc::channel::<io::Result<Bytes>>(ENCODER_OUTPUT_CHANNEL_CAPACITY);

    tokio::spawn(async move {
        if total_objects == 0 {
            if let Some(item) = entry_rx.recv().await {
                let err = match item {
                    Ok(_) => {
                        io::Error::other("pack stream received an entry when total_objects is 0")
                    }
                    Err(err) => err,
                };
                let _ = out_tx.send(Err(err)).await;
                return;
            }
            let _ = out_tx
                .send(Ok(Bytes::from(empty_pack_bytes(hash_kind))))
                .await;
            return;
        }

        let (encoder_entry_tx, encoder_entry_rx) = tokio::sync::mpsc::channel::<
            MetaAttached<Entry, EntryMeta>,
        >(ENCODER_ADAPTER_CHANNEL_CAPACITY);
        let (raw_tx, mut raw_rx) =
            tokio::sync::mpsc::channel::<Vec<u8>>(ENCODER_OUTPUT_CHANNEL_CAPACITY);
        let (feed_err_tx, mut feed_err_rx) = tokio::sync::oneshot::channel::<io::Error>();

        let encode_handle = tokio::spawn(async move {
            let mut encoder =
                PackEncoder::new_with_hash_kind(hash_kind, total_objects, window, raw_tx);
            encoder.encode(encoder_entry_rx).await
        });

        // Feed entries from a dedicated task so the output channel below is
        // drained concurrently (preventing the bounded-channel circular-wait
        // deadlock documented in ADR-IG-01).
        let feed_handle = tokio::spawn(async move {
            let mut sent = 0_usize;
            let mut encoder_closed = false;
            while let Some(item) = entry_rx.recv().await {
                let entry = match item {
                    Ok(entry) => entry,
                    Err(err) => {
                        let _ = feed_err_tx.send(err);
                        return;
                    }
                };
                if sent >= total_objects {
                    let _ = feed_err_tx.send(io::Error::other(format!(
                        "pack stream exceeded declared object count {total_objects}"
                    )));
                    return;
                }
                // Upstream git-internal's `magic_sort` computes
                // `content_sort_key` for path-less entries, shifting the first
                // 8 bytes into a u64 by `(8 - len) * 8` — 64 for a 0-byte
                // payload, i.e. a left-shift overflow panic in overflow-checked
                // builds. Empty blobs and trees are common, so with deltas
                // enabled they get a synthetic path that routes them into the
                // path-aware ordering branch instead. The path is sort metadata
                // only — it is never written into the pack — and empty payloads
                // can neither serve as nor become delta objects (the similarity
                // pre-filter rejects size-0 pairs).
                let meta = if window > 0 && entry.data.is_empty() {
                    EntryMeta {
                        file_path: Some(format!("empty/{sent}")),
                        ..EntryMeta::default()
                    }
                } else {
                    EntryMeta::default()
                };
                let meta_entry = MetaAttached { inner: entry, meta };
                if encoder_entry_tx.send(meta_entry).await.is_err() {
                    encoder_closed = true;
                    break;
                }
                sent += 1;
            }
            if !encoder_closed && sent != total_objects {
                let _ = feed_err_tx.send(io::Error::other(format!(
                    "pack stream ended early: expected {total_objects} objects, got {sent}"
                )));
            }
            // `encoder_entry_tx` is dropped here, signalling end-of-input to the encoder.
        });

        let mut feed_err_open = true;
        loop {
            tokio::select! {
                biased;
                _ = out_tx.closed() => {
                    feed_handle.abort();
                    encode_handle.abort();
                    return;
                }
                res = &mut feed_err_rx, if feed_err_open => {
                    feed_err_open = false;
                    if let Ok(err) = res {
                        encode_handle.abort();
                        drop(raw_rx);
                        let _ = out_tx.send(Err(err)).await;
                        return;
                    }
                }
                maybe_chunk = raw_rx.recv() => {
                    match maybe_chunk {
                        Some(chunk) => {
                            if out_tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                                feed_handle.abort();
                                encode_handle.abort();
                                return;
                            }
                        }
                        None => break,
                    }
                }
            }
        }

        if let Err(error) = feed_handle.await {
            encode_handle.abort();
            let _ = out_tx
                .send(Err(io::Error::other(format!(
                    "pack feed task panicked: {error}"
                ))))
                .await;
            return;
        }
        if feed_err_open && let Ok(err) = feed_err_rx.try_recv() {
            encode_handle.abort();
            let _ = out_tx.send(Err(err)).await;
            return;
        }

        match encode_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let _ = out_tx
                    .send(Err(io::Error::other(format!(
                        "pack encoding failed: {error}"
                    ))))
                    .await;
            }
            Err(error) => {
                let _ = out_tx
                    .send(Err(io::Error::other(format!(
                        "pack encode task panicked: {error}"
                    ))))
                    .await;
            }
        }
    });

    out_rx
}

/// Encode already-loaded entries into the raw bytes of a pack stream.
///
/// Public so both the disk path (below) and callers that need the bytes without
/// a file can share the one encoder. `hash_kind` is passed to
/// [`PackEncoder::new_with_hash_kind`] so a Tokio worker thread does not need a
/// matching thread-local.
pub async fn encode_pack_bytes(entries: Vec<Entry>, hash_kind: HashKind) -> io::Result<Vec<u8>> {
    encode_pack_bytes_with_window(entries, hash_kind, 0).await
}

/// [`encode_pack_bytes`] with an explicit delta-compression window.
///
/// `window == 0` selects independent zlib encoding (no delta objects); a
/// non-zero window enables the encoder's sliding-window delta search with the
/// given candidate-window size. The upstream encoder applies a fixed delta
/// chain cap of 50 (git-internal `MAX_CHAIN_LEN`) regardless of any depth
/// value, so depth capping is an upstream dependency (ER-MX-03 in
/// `docs/development/plan/issues/481.md`); packs stay valid either way.
pub async fn encode_pack_bytes_with_window(
    entries: Vec<Entry>,
    hash_kind: HashKind,
    window: usize,
) -> io::Result<Vec<u8>> {
    let total_objects = entries.len();
    let (entry_tx, entry_rx) = tokio::sync::mpsc::channel(STREAM_CHANNEL_CAPACITY);
    let mut stream_rx = encode_pack_stream(entry_rx, total_objects, hash_kind, window);

    let feed_handle = tokio::spawn(async move {
        for entry in entries {
            if entry_tx.send(Ok(entry)).await.is_err() {
                break;
            }
        }
    });

    let mut pack_data = Vec::new();
    while let Some(chunk) = stream_rx.recv().await {
        pack_data.extend_from_slice(&chunk?);
    }

    feed_handle
        .await
        .map_err(|error| io::Error::other(format!("pack feed task panicked: {error}")))?;
    Ok(pack_data)
}

/// Encode the objects named by `hashes` into the raw bytes of a pack stream.
///
/// Returns `Ok(None)` when `hashes` is empty (`PackEncoder` cannot encode a
/// zero-object pack). This is the shared front door used by both the on-disk
/// writer below and callers that want the bytes directly (e.g. `pack-objects
/// --stdout`).
pub async fn encode_hashes_to_pack(
    storage: &ClientStorage,
    hashes: &[ObjectHash],
    hash_kind: HashKind,
) -> io::Result<Option<Vec<u8>>> {
    encode_hashes_to_pack_with_window(storage, hashes, hash_kind, 0).await
}

/// [`encode_hashes_to_pack`] with an explicit delta-compression window.
pub async fn encode_hashes_to_pack_with_window(
    storage: &ClientStorage,
    hashes: &[ObjectHash],
    hash_kind: HashKind,
    window: usize,
) -> io::Result<Option<Vec<u8>>> {
    if hashes.is_empty() {
        return Ok(None);
    }
    let mut entries = Vec::with_capacity(hashes.len());
    for hash in hashes {
        entries.push(entry_from_storage(storage, hash)?);
    }
    Ok(Some(
        encode_pack_bytes_with_window(entries, hash_kind, window).await?,
    ))
}

/// Encode `hashes` into a new pack under `pack_dir`, writing both the `.pack`
/// and its `.idx`.
///
/// The pack is named `pack-<trailer-checksum>` after its own trailing checksum,
/// matching Git's on-disk convention and guaranteeing the `.pack`/`.idx` pair
/// share a stable, content-derived name. Returns the written `.pack` path, or
/// `Ok(None)` when `hashes` is empty (`PackEncoder` cannot encode a zero-object
/// pack, and an empty pack would be pointless on disk).
/// A pack that was written, and whether its NAME is durable.
///
/// `durable` is `true` only when the directory entries naming the pack and
/// its index were successfully `fsync`ed. Callers that go on to delete the
/// objects' other copy (`repack -d`, the `loose-objects` maintenance task,
/// old-pack deletion) must refuse when it is `false`: file contents that
/// survive a crash under a name that does not are not a copy.
#[derive(Debug, Clone)]
pub struct PackPublication {
    pub path: PathBuf,
    pub durable: bool,
}

/// Serialize publication of one content-addressed pack with fetch installers.
/// The file stays in place after unlock so other users in a shared repository
/// can open it read-only even when they cannot create or write it.
struct PackInstallLock {
    _file: fs::File,
}

impl PackInstallLock {
    fn acquire(path: &Path) -> io::Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match try_lock_pack_install(path)? {
                Some(file) => return Ok(Self { _file: file }),
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "timed out waiting to install pack '{}'; retry after the other writer finishes",
                            path.display()
                        ),
                    ));
                }
            }
        }
    }
}

#[cfg(unix)]
fn try_lock_pack_install(path: &Path) -> io::Result<Option<fs::File>> {
    use std::os::fd::AsRawFd;

    let file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => fs::File::open(path)?,
        Err(error) => return Err(error),
    };
    // SAFETY: the descriptor remains open for the lifetime of PackInstallLock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(None),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn try_lock_pack_install(path: &Path) -> io::Result<Option<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;

    let open = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(path)
    {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            fs::OpenOptions::new().read(true).share_mode(0).open(path)
        }
        Err(error) => Err(error),
    };
    match open {
        Ok(file) => Ok(Some(file)),
        Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(all(not(unix), not(windows)))]
fn try_lock_pack_install(_path: &Path) -> io::Result<Option<fs::File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cross-process pack installation locking is unsupported on this platform",
    ))
}

fn file_matches_bytes(path: &Path, expected: &[u8]) -> io::Result<bool> {
    let mut file = fs::File::open(path)?;
    if file.metadata()?.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut buffer = [0_u8; 64 * 1024];
    for chunk in expected.chunks(buffer.len()) {
        file.read_exact(&mut buffer[..chunk.len()])?;
        if buffer[..chunk.len()] != *chunk {
            return Ok(false);
        }
    }
    Ok(true)
}

fn files_are_identical(left: &Path, right: &Path) -> io::Result<bool> {
    let mut left_file = fs::File::open(left)?;
    let mut right_file = fs::File::open(right)?;
    let length = left_file.metadata()?.len();
    if length != right_file.metadata()?.len() {
        return Ok(false);
    }
    let mut left_buffer = [0_u8; 64 * 1024];
    let mut right_buffer = [0_u8; 64 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let size = remaining.min(left_buffer.len() as u64) as usize;
        left_file.read_exact(&mut left_buffer[..size])?;
        right_file.read_exact(&mut right_buffer[..size])?;
        if left_buffer[..size] != right_buffer[..size] {
            return Ok(false);
        }
        remaining -= size as u64;
    }
    Ok(true)
}

fn existing_index_is_v1(path: &Path, hash_kind: HashKind) -> io::Result<bool> {
    let mut header = [0_u8; 8];
    fs::File::open(path)?.read_exact(&mut header)?;
    if header[..4] == [0xff, b't', b'O', b'c'] {
        if header[4..] != 2_u32.to_be_bytes() {
            return Err(io::Error::other(format!(
                "existing pack index '{}' uses an unsupported version",
                path.display()
            )));
        }
        return Ok(false);
    }
    if hash_kind != HashKind::Sha1 {
        return Err(io::Error::other(format!(
            "existing pack index '{}' has no v2 header for a non-SHA-1 repository",
            path.display()
        )));
    }
    Ok(true)
}

/// Explicit pack index format requested by callers such as
/// `pack-objects --index-version=<version>[,<offset>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackIndexVersion {
    /// Pack index format v1 (supports both SHA-1 and SHA-256).
    V1,
    /// Pack index format v2 with an optional 32-bit offset spill threshold.
    V2 { off32_limit: Option<u64> },
}

pub async fn write_pack_with_index(
    storage: &ClientStorage,
    hashes: &[ObjectHash],
    pack_dir: &Path,
    hash_kind: HashKind,
) -> io::Result<Option<PackPublication>> {
    write_pack_with_index_with_window(storage, hashes, pack_dir, hash_kind, 0).await
}

/// Write a pack and index under `pack_dir` using `<prefix>-<checksum>.{pack,idx}`
/// and an explicit [`PackIndexVersion`].
pub async fn write_pack_with_options(
    storage: &ClientStorage,
    hashes: &[ObjectHash],
    pack_dir: &Path,
    prefix: &str,
    hash_kind: HashKind,
    index_version: Option<PackIndexVersion>,
) -> io::Result<Option<PackPublication>> {
    let Some(pack_bytes) = encode_hashes_to_pack_with_window(storage, hashes, hash_kind, 0).await?
    else {
        return Ok(None);
    };

    publish_pack_bytes_with_options(&pack_bytes, pack_dir, prefix, hash_kind, index_version)
        .map(Some)
}

/// [`write_pack_with_index`] with an explicit delta-compression window
/// (0 = no deltas). `repack` forwards the resolved `--window` value here.
pub async fn write_pack_with_index_with_window(
    storage: &ClientStorage,
    hashes: &[ObjectHash],
    pack_dir: &Path,
    hash_kind: HashKind,
    window: usize,
) -> io::Result<Option<PackPublication>> {
    let Some(pack_bytes) =
        encode_hashes_to_pack_with_window(storage, hashes, hash_kind, window).await?
    else {
        return Ok(None);
    };

    publish_pack_bytes(&pack_bytes, pack_dir, hash_kind).map(Some)
}

fn publish_pack_bytes(
    pack_bytes: &[u8],
    pack_dir: &Path,
    hash_kind: HashKind,
) -> io::Result<PackPublication> {
    publish_pack_bytes_with_options(pack_bytes, pack_dir, "pack", hash_kind, None)
}

fn publish_pack_bytes_with_options(
    pack_bytes: &[u8],
    pack_dir: &Path,
    prefix: &str,
    hash_kind: HashKind,
    index_version: Option<PackIndexVersion>,
) -> io::Result<PackPublication> {
    // The trailer is the last `hash_kind.size()` bytes of the stream.
    let checksum_len = hash_kind.size();
    if pack_bytes.len() < checksum_len {
        return Err(io::Error::other(
            "pack encoder produced a stream shorter than its trailer",
        ));
    }
    let checksum = &pack_bytes[pack_bytes.len() - checksum_len..];
    let name = format!("{prefix}-{}", hex::encode(checksum));

    fs::create_dir_all(pack_dir)?;
    let pack_path = pack_dir.join(format!("{name}.pack"));
    let index_path = pack_dir.join(format!("{name}.idx"));
    let lock_path = pack_dir.join(format!("{name}.install.lock"));
    // Acquire before the final pack name becomes visible. Readers treat a
    // pack without an index as pending only while this same lock is held.
    let _install_lock = PackInstallLock::acquire(&lock_path)?;
    let pack_exists = pack_path.try_exists()?;
    let index_exists = index_path.try_exists()?;
    if pack_exists != index_exists {
        let repair = if pack_exists {
            format!(
                "run 'libra index-pack {}' to rebuild its index",
                pack_path.display()
            )
        } else {
            "restore the missing pack or remove the orphan index".to_string()
        };
        return Err(io::Error::other(format!(
            "pack '{}' and index '{}' are incomplete; {repair}, then retry",
            pack_path.display(),
            index_path.display(),
        )));
    }
    if pack_exists && !file_matches_bytes(&pack_path, pack_bytes)? {
        return Err(io::Error::other(format!(
            "existing pack '{}' differs from encoded contents; repair the object store before retrying",
            pack_path.display()
        )));
    }

    // IN-06: Resolve shared repository mode BEFORE publishing either `.pack`
    // or `.idx` so config-read failures never leave published artifacts behind.
    let shared_mode =
        crate::utils::shared_perm::get_shared_mode_for_path(&pack_path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to read core.sharedRepository for '{}': {err}",
                    pack_path.display()
                ),
            )
        })?;

    // Stage both complete files in a private directory on the same filesystem.
    // create_new/File::create retain the repository's umask-derived file mode,
    // shared permissions are applied to the pinned staged descriptors before
    // publication, and hard_link publishes each name without replacing another
    // writer's already visible file. A failed second publication leaves a
    // complete orphan pack for explicit repair; it is never unlinked under
    // readers.
    {
        let staging = tempfile::tempdir_in(pack_dir)?;
        let staged_pack = staging.path().join(format!("{name}.pack"));
        let staged_index = staging.path().join(format!("{name}.idx"));
        let mut staged_pack_file = None;
        let source_pack = if pack_exists {
            &pack_path
        } else {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_pack)?;
            file.write_all(pack_bytes)?;
            file.sync_all()?;
            staged_pack_file = Some(file);
            &staged_pack
        };
        let pack_str = source_pack
            .to_str()
            .ok_or_else(|| io::Error::other("pack path is not valid UTF-8"))?;
        let index_str = staged_index
            .to_str()
            .ok_or_else(|| io::Error::other("index path is not valid UTF-8"))?;
        // The async encoder may resume on a different worker thread. Index
        // decoding also consults thread-local hash state on this thread.
        set_hash_kind(hash_kind);
        match index_version {
            Some(PackIndexVersion::V1) => {
                crate::internal::index_pack::v1::build_index_v1_with_hash_kind(
                    pack_str, index_str, hash_kind,
                )
            }
            Some(PackIndexVersion::V2 { off32_limit }) => {
                crate::internal::index_pack::v2::build_index_v2_with_off32_limit(
                    pack_str,
                    index_str,
                    off32_limit,
                )
            }
            None => {
                let use_v1 = index_exists && existing_index_is_v1(&index_path, hash_kind)?;
                if use_v1 {
                    build_index_v1(pack_str, index_str)
                } else {
                    build_index_v2(pack_str, index_str)
                }
            }
        }
        .map_err(|error| io::Error::other(format!("failed to index pack: {error}")))?;
        if index_exists {
            if !files_are_identical(&staged_index, &index_path)? {
                return Err(io::Error::other(format!(
                    "existing pack index '{}' does not match the pack; repair the object store before retrying",
                    index_path.display()
                )));
            }
            if let Some(shared_mode) = shared_mode.as_ref() {
                crate::utils::shared_perm::adjust_shared_perm_for_pack(&pack_path, shared_mode)
                    .map_err(|err| {
                        io::Error::new(
                            err.kind(),
                            format!(
                                "failed to adjust shared permissions on pack '{}': {err}",
                                pack_path.display()
                            ),
                        )
                    })?;
            }
        } else {
            let staged_pack_file = staged_pack_file.take().ok_or_else(|| {
                io::Error::other(format!(
                    "missing staged pack file handle before publishing '{}'",
                    pack_path.display()
                ))
            })?;
            let staged_index_file = open_staged_regular_file(staging.path(), &staged_index)?;
            staged_index_file.sync_all()?;

            // IN-06: Adjust `pack_dir` and the pinned staged `.pack`/`.idx` file
            // descriptors BEFORE hard-linking either name into `pack_dir`. If
            // permission adjustment fails, neither file is published; once
            // published, both files carry their final shared mode immediately.
            if let Some(shared_mode) = shared_mode.as_ref() {
                crate::utils::shared_perm::adjust_shared_perm_for_staged_pack(
                    pack_dir,
                    &pack_path,
                    &staged_pack_file,
                    &staged_index_file,
                    shared_mode,
                )
                .map_err(|err| {
                    io::Error::new(
                        err.kind(),
                        format!(
                            "failed to adjust shared permissions on pack '{}': {err}",
                            pack_path.display()
                        ),
                    )
                })?;
            }
            drop(staged_pack_file);
            drop(staged_index_file);

            publish_staged_file(&staged_pack, &pack_path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("failed to publish pack '{}': {error}", pack_path.display()),
                )
            })?;
            publish_staged_file(&staged_index, &index_path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "failed to publish index '{}' for pack '{}': {error}; run 'libra index-pack {}' to repair before retrying",
                        index_path.display(),
                        pack_path.display(),
                        pack_path.display()
                    ),
                )
            })?;
        }
    }

    // The pack becomes the ONLY home of the objects it holds: `repack -d` and
    // the `loose-objects` maintenance task unlink the loose copies right
    // after this returns. A pack that exists only in the page cache is not a
    // copy — a power loss between the write and the unlink would take
    // reachable objects with it. So the pack, its index, and the directory
    // entries naming them are made durable HERE, where the callers cannot
    // forget to, rather than at each deletion site.
    //
    // File contents first, then the directory: syncing the entry before the
    // bytes it names would make a name durable for data that is not. On Windows
    // the staged files were flushed through their writable handles and moved
    // into place with MOVEFILE_WRITE_THROUGH, so there is no read-only
    // File::open().sync_all() that would fail with access denied.
    #[cfg(not(windows))]
    {
        fsync_path(&pack_path)?;
        fsync_path(&index_path)?;
    }

    // A directory sync that cannot be PROVEN is reported, not swallowed. The
    // file data is durable either way, so creating a pack stays allowed; what
    // is not allowed is treating an unproven directory entry as licence to
    // delete the only other copy of those objects, which is the caller's
    // decision to make and now the caller's information to make it with.
    let durable = fsync_dir(pack_dir)?;
    // The PARENT is synced unconditionally, not only when this call created
    // `objects/pack`. `init` precreates that directory, so a "created here"
    // condition is false on every normal repository — and an entry that has
    // never been synced is exactly as losable whether this process made it or
    // an earlier one did. The cost is one more directory fsync per pack.
    let durable = durable
        && match pack_dir.parent() {
            Some(parent) => fsync_dir(parent)?,
            None => true,
        };

    Ok(PackPublication {
        path: pack_path,
        durable,
    })
}

#[cfg(unix)]
fn open_staged_regular_file(
    staging_dir: &std::path::Path,
    path: &std::path::Path,
) -> io::Result<fs::File> {
    let dir = crate::utils::object::open_directory_tree_no_follow(staging_dir)?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "staged file has no file name")
    })?;
    crate::utils::object::open_regular_file_at_no_follow(&dir, name)
}

#[cfg(windows)]
fn open_staged_regular_file(
    _staging_dir: &std::path::Path,
    path: &std::path::Path,
) -> io::Result<fs::File> {
    // FlushFileBuffers requires GENERIC_WRITE; File::open only requests read.
    fs::OpenOptions::new().read(true).write(true).open(path)
}

#[cfg(all(not(unix), not(windows)))]
fn open_staged_regular_file(
    _staging_dir: &std::path::Path,
    path: &std::path::Path,
) -> io::Result<fs::File> {
    fs::File::open(path)
}

#[cfg(unix)]
fn publish_staged_file(staged: &std::path::Path, destination: &std::path::Path) -> io::Result<()> {
    fs::hard_link(staged, destination)
}

#[cfg(windows)]
fn publish_staged_file(staged: &std::path::Path, destination: &std::path::Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let source = crate::utils::windows_fs::wide(staged.as_os_str())?;
    let destination = crate::utils::windows_fs::wide(destination.as_os_str())?;
    // Omitting MOVEFILE_REPLACE_EXISTING preserves the no-overwrite contract
    // of hard_link. WRITE_THROUGH flushes the directory entry before returning
    // after the staged file was synced through its writable handle.
    // SAFETY: both buffers are NUL-terminated and live for the synchronous call.
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(not(unix), not(windows)))]
fn publish_staged_file(staged: &std::path::Path, destination: &std::path::Path) -> io::Result<()> {
    fs::hard_link(staged, destination)
}

/// `fsync` one file by path.
#[cfg(not(windows))]
fn fsync_path(path: &std::path::Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

/// `fsync` a directory so the entries created inside it survive a crash.
///
/// Returns whether durability was actually PROVEN. On POSIX this opens and
/// syncs the directory; on Windows both pack files are published with
/// `MOVEFILE_WRITE_THROUGH` after writable-handle flushes, which proves the
/// names durably, so the result is `true`.
#[cfg(not(windows))]
fn fsync_dir(dir: &std::path::Path) -> io::Result<bool> {
    // Every "this platform or filesystem will not sync a directory" answer is
    // `false`, never an error: a pack whose CONTENTS are durable is still a
    // valid pack, and failing the write would break `pack-objects` and every
    // other non-deleting caller on a filesystem that simply does not support
    // the operation. Only deletion requires the `true`.
    match std::fs::File::open(dir) {
        Ok(handle) => match handle.sync_all() {
            Ok(()) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::Unsupported
                        | io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        },
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn fsync_dir(_dir: &std::path::Path) -> io::Result<bool> {
    Ok(true)
}

/// Git cruft pack `.mtimes` v1 magic bytes (`"MTME"`).
pub const MTIMES_MAGIC: [u8; 4] = *b"MTME";
/// Git cruft pack `.mtimes` format version 1.
pub const MTIMES_VERSION: u32 = 1;

/// Metadata returned after publishing a cruft `.mtimes` sidecar file.
#[derive(Debug, Clone)]
pub struct MtimesPublication {
    pub path: PathBuf,
    pub object_count: usize,
    pub durable: bool,
}

fn mtimes_hash_id(hash_kind: HashKind) -> io::Result<u32> {
    match hash_kind {
        HashKind::Sha1 => Ok(1),
        HashKind::Sha256 => Ok(2),
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(".mtimes does not support hash algorithm {other:?}"),
        )),
    }
}

/// Maximum object count accepted when reading/writing cruft `.mtimes` sidecars.
const MAX_MTIMES_OBJECTS: usize = 4_000_000;

fn validate_mtimes_object_count(count: usize) -> io::Result<()> {
    if count > MAX_MTIMES_OBJECTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("mtimes object count {count} exceeds maximum limit ({MAX_MTIMES_OBJECTS})"),
        ));
    }
    Ok(())
}

fn allocate_mtimes_map(count: usize) -> io::Result<std::collections::HashMap<ObjectHash, u32>> {
    validate_mtimes_object_count(count)?;
    let mut map = std::collections::HashMap::new();
    map.try_reserve(count).map_err(|err| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("cannot reserve mtimes map for {count} objects: {err}"),
        )
    })?;
    Ok(map)
}

fn parse_idx_hashes_and_pack_checksum(
    idx_bytes: &[u8],
    hash_kind: HashKind,
) -> io::Result<(Vec<ObjectHash>, Vec<u8>)> {
    let hash_len = hash_kind.size();
    if idx_bytes.len() < hash_len * 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pack index shorter than trailer",
        ));
    }
    let pack_checksum =
        idx_bytes[idx_bytes.len() - hash_len * 2..idx_bytes.len() - hash_len].to_vec();
    let entries = if idx_bytes.starts_with(&[0xff, b't', b'O', b'c']) {
        if idx_bytes.len() >= 1032 {
            let declared = u32::from_be_bytes([
                idx_bytes[1028],
                idx_bytes[1029],
                idx_bytes[1030],
                idx_bytes[1031],
            ]) as usize;
            validate_mtimes_object_count(declared)?;
        }
        git_internal::internal::pack::pack_index::parse_idx_v2(idx_bytes, hash_kind)
            .map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, format!("parse idx v2: {err}"))
            })?
            .entries
    } else if hash_kind == HashKind::Sha1 {
        if idx_bytes.len() >= 1024 {
            let declared = u32::from_be_bytes([
                idx_bytes[1020],
                idx_bytes[1021],
                idx_bytes[1022],
                idx_bytes[1023],
            ]) as usize;
            validate_mtimes_object_count(declared)?;
        }
        git_internal::internal::pack::pack_index::parse_idx_v1(idx_bytes)
            .map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, format!("parse idx v1: {err}"))
            })?
            .entries
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pack index v1 is unsupported for SHA-256 repositories",
        ));
    };
    validate_mtimes_object_count(entries.len())?;
    let mut hashes = Vec::new();
    hashes.try_reserve_exact(entries.len()).map_err(|err| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!(
                "cannot reserve hash list for {} objects: {err}",
                entries.len()
            ),
        )
    })?;
    for entry in entries {
        hashes.push(entry.hash);
    }
    Ok((hashes, pack_checksum))
}

/// Maximum `.idx` file size accepted when reading/writing cruft `.mtimes` sidecars (512 MiB).
const MAX_IDX_FILE_BYTES: u64 = 512 * 1024 * 1024;

fn read_idx_file_bounded(idx_path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::File::open(idx_path)?;
    let file_len = file.metadata()?.len();
    if file_len > MAX_IDX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "pack index '{}' length {file_len} exceeds maximum limit ({MAX_IDX_FILE_BYTES} bytes)",
                idx_path.display()
            ),
        ));
    }
    let reserve_len = usize::try_from(file_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "pack index '{}' length {file_len} exceeds platform address space",
                idx_path.display()
            ),
        )
    })?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(reserve_len).map_err(|err| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!(
                "cannot allocate {reserve_len} bytes for pack index '{}': {err}",
                idx_path.display()
            ),
        )
    })?;
    file.take(MAX_IDX_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IDX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "pack index '{}' exceeds maximum limit ({MAX_IDX_FILE_BYTES} bytes)",
                idx_path.display()
            ),
        ));
    }
    Ok(bytes)
}

/// Write a Git-format cruft pack `.mtimes` v1 file paired with `pack_path` and
/// `idx_path`, recording each object's 32-bit Unix mtime in `.idx` sorted OID
/// order (`PLM-08` / `#674`).
pub fn write_mtimes_file(
    pack_path: &Path,
    idx_path: &Path,
    mtimes: &std::collections::HashMap<ObjectHash, u32>,
    default_mtime: u32,
    hash_kind: HashKind,
) -> io::Result<MtimesPublication> {
    let idx_bytes = read_idx_file_bounded(idx_path)?;
    let (hashes, pack_checksum) = parse_idx_hashes_and_pack_checksum(&idx_bytes, hash_kind)?;
    validate_mtimes_object_count(hashes.len())?;
    let hash_len = hash_kind.size();
    let out_len = 12usize
        .checked_add(hashes.len().checked_mul(4).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "mtimes entry count overflow")
        })?)
        .and_then(|v| v.checked_add(hash_len * 2))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "mtimes length overflow"))?;

    let hash_id = mtimes_hash_id(hash_kind)?;
    let mut out = Vec::new();
    out.try_reserve_exact(out_len).map_err(|err| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!("cannot allocate {out_len} bytes for mtimes output: {err}"),
        )
    })?;
    out.extend_from_slice(&MTIMES_MAGIC);
    out.extend_from_slice(&MTIMES_VERSION.to_be_bytes());
    out.extend_from_slice(&hash_id.to_be_bytes());
    for hash in &hashes {
        let ts = mtimes.get(hash).copied().unwrap_or(default_mtime);
        out.extend_from_slice(&ts.to_be_bytes());
    }
    out.extend_from_slice(&pack_checksum);

    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&out);
    let file_checksum = hasher.finalize_object_hash();
    out.extend_from_slice(file_checksum.as_ref());

    let mtimes_path = pack_path.with_extension("mtimes");
    let durable = crate::internal::pack_bitmap::write_sidecar_atomic(&mtimes_path, &out)?;

    Ok(MtimesPublication {
        path: mtimes_path,
        object_count: hashes.len(),
        durable,
    })
}

/// Read and validate a Git-format `.mtimes` v1 file paired with `idx_path`,
/// returning a map from object OID to its recorded 32-bit Unix mtime.
pub fn read_mtimes_file(
    mtimes_path: &Path,
    idx_path: &Path,
    hash_kind: HashKind,
) -> io::Result<std::collections::HashMap<ObjectHash, u32>> {
    let idx_bytes = read_idx_file_bounded(idx_path)?;
    let (hashes, expected_pack_checksum) =
        parse_idx_hashes_and_pack_checksum(&idx_bytes, hash_kind)?;
    validate_mtimes_object_count(hashes.len())?;
    let hash_len = hash_kind.size();
    let expected_len = 12usize
        .checked_add(hashes.len().checked_mul(4).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "mtimes entry count overflow")
        })?)
        .and_then(|v| v.checked_add(hash_len * 2))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "mtimes length overflow"))?;
    let expected_len_u64 = expected_len as u64;

    let file = fs::File::open(mtimes_path)?;
    let actual_len = file.metadata()?.len();
    if actual_len != expected_len_u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "mtimes file '{}' length {actual_len} does not match expected {expected_len}",
                mtimes_path.display()
            ),
        ));
    }

    let mut bytes = Vec::new();
    bytes.try_reserve_exact(expected_len).map_err(|err| {
        io::Error::new(
            io::ErrorKind::OutOfMemory,
            format!(
                "cannot allocate {expected_len} bytes for mtimes file '{}': {err}",
                mtimes_path.display()
            ),
        )
    })?;
    file.take(expected_len_u64.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "mtimes file '{}' length {} does not match expected {expected_len}",
                mtimes_path.display(),
                bytes.len()
            ),
        ));
    }
    if &bytes[0..4] != MTIMES_MAGIC.as_slice() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid .mtimes magic (expected MTME)",
        ));
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != MTIMES_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported .mtimes version {version}"),
        ));
    }
    let hash_id = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if hash_id != mtimes_hash_id(hash_kind)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected .mtimes hash id {hash_id}"),
        ));
    }

    let trailer_start = 12 + hashes.len() * 4;
    let pack_checksum_slice = &bytes[trailer_start..trailer_start + hash_len];
    if pack_checksum_slice != expected_pack_checksum.as_slice() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            ".mtimes pack checksum does not match paired .idx",
        ));
    }

    let file_checksum_start = trailer_start + hash_len;
    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&bytes[..file_checksum_start]);
    let computed = hasher.finalize_object_hash();
    if computed.as_ref() != &bytes[file_checksum_start..] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            ".mtimes trailing file checksum mismatch",
        ));
    }

    let mut map = allocate_mtimes_map(hashes.len())?;
    for (idx, hash) in hashes.into_iter().enumerate() {
        let off = 12 + idx * 4;
        let ts = u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        map.insert(hash, ts);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use git_internal::{
        hash::{HashKind, ObjectHash, set_hash_kind},
        internal::{object::blob::Blob, pack::entry::Entry},
    };

    use super::{
        PackInstallLock, encode_pack_bytes, encode_pack_bytes_with_window, encode_pack_stream,
        publish_pack_bytes, try_lock_pack_install,
    };

    fn valid_pack_bytes() -> Vec<u8> {
        set_hash_kind(HashKind::Sha1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime
            .block_on(encode_pack_bytes(
                vec![Entry::from(Blob::from_content("pack publication"))],
                HashKind::Sha1,
            ))
            .expect("encode valid test pack")
    }

    #[test]
    fn pack_install_lock_serializes_writers() {
        let dir = tempfile::tempdir().expect("temporary pack directory");
        let path = dir.path().join("pack-test.install.lock");
        let first = PackInstallLock::acquire(&path).expect("first writer lock");
        assert!(
            try_lock_pack_install(&path)
                .expect("probe contended lock")
                .is_none()
        );
        drop(first);
        assert!(
            try_lock_pack_install(&path)
                .expect("probe released lock")
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn pack_install_lock_reopens_existing_read_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temporary pack directory");
        let path = dir.path().join("pack-test.install.lock");
        drop(PackInstallLock::acquire(&path).expect("create lock file"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
            .expect("make lock file read-only");
        let lock = PackInstallLock::acquire(&path).expect("lock existing read-only file");
        assert!(
            try_lock_pack_install(&path)
                .expect("probe contended lock")
                .is_none()
        );
        drop(lock);
    }

    #[test]
    fn existing_pack_and_v2_index_are_reused_without_overwrite() {
        let bytes = valid_pack_bytes();
        let dir = tempfile::tempdir().expect("temporary pack directory");
        let first =
            publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).expect("publish pack and index");
        let index = first.path.with_extension("idx");
        let index_bytes = std::fs::read(&index).expect("read published index");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&first.path, std::fs::Permissions::from_mode(0o444))
                .expect("make published pack read-only");
            std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o444))
                .expect("make published index read-only");
        }
        let second = publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1)
            .expect("reuse existing complete pair");
        assert_eq!(first.path, second.path);
        assert_eq!(std::fs::read(&first.path).expect("read pack"), bytes);
        assert_eq!(std::fs::read(&index).expect("read index"), index_bytes);
    }

    #[test]
    fn existing_sha1_v1_index_is_accepted_when_it_matches_pack() {
        let bytes = valid_pack_bytes();
        let dir = tempfile::tempdir().expect("temporary pack directory");
        let first =
            publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).expect("publish pack and index");
        let index = first.path.with_extension("idx");
        let v1 = dir.path().join("index-v1.tmp");
        crate::internal::index_pack::build_index_v1(
            first.path.to_str().expect("pack path"),
            v1.to_str().expect("temporary index path"),
        )
        .expect("build v1 index");
        std::fs::remove_file(&index).expect("remove v2 index");
        std::fs::rename(&v1, &index).expect("replace index with valid v1");
        publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).expect("reuse valid v1 index");
    }

    #[test]
    fn incomplete_or_conflicting_published_pair_fails_closed() {
        let bytes = valid_pack_bytes();
        let dir = tempfile::tempdir().expect("temporary pack directory");
        let first =
            publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).expect("publish pack and index");
        let index = first.path.with_extension("idx");
        let original_index = std::fs::read(&index).expect("read index");

        std::fs::remove_file(&index).expect("make orphan pack");
        assert!(publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).is_err());
        assert_eq!(std::fs::read(&first.path).expect("read orphan"), bytes);

        std::fs::write(&index, &original_index).expect("restore index");
        std::fs::write(&first.path, b"corrupt pack").expect("corrupt pack");
        assert!(publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).is_err());
        assert_eq!(
            std::fs::read(&first.path).expect("read conflict"),
            b"corrupt pack"
        );

        std::fs::write(&first.path, &bytes).expect("restore pack");
        let mut corrupt_index = original_index;
        let last = corrupt_index.last_mut().expect("nonempty index");
        *last ^= 1;
        std::fs::write(&index, &corrupt_index).expect("corrupt index");
        assert!(publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).is_err());
        assert_eq!(
            std::fs::read(&index).expect("read index conflict"),
            corrupt_index
        );
    }

    #[test]
    fn index_failure_leaves_no_public_pack() {
        let mut bytes = valid_pack_bytes();
        bytes[..4].copy_from_slice(b"FAIL");
        let checksum = hex::encode(&bytes[bytes.len() - HashKind::Sha1.size()..]);
        let dir = tempfile::tempdir().expect("temporary pack directory");
        assert!(publish_pack_bytes(&bytes, dir.path(), HashKind::Sha1).is_err());
        assert!(!dir.path().join(format!("pack-{checksum}.pack")).exists());
        assert!(!dir.path().join(format!("pack-{checksum}.idx")).exists());
    }

    /// A pack entry for the canonical empty tree (0-byte payload).
    pub(super) fn empty_tree_entry() -> Entry {
        use git_internal::internal::object::{ObjectTrait, tree::Tree};
        let hash = ObjectHash::from_bytes(&[0u8; 20]).expect("zero placeholder sha1 hash");
        Entry::from(Tree::from_bytes(&[], hash).expect("empty tree parses"))
    }

    /// A non-zero window enables delta compression: several near-identical
    /// blobs encode to fewer bytes than the same set at window 0 (independent
    /// zlib). This pins the window forwarding contract (ADR-MX-09): the window
    /// value reaches the encoder rather than always selecting the no-delta
    /// path.
    #[test]
    fn nonzero_window_enables_delta_compression() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        // Long common prefix with a tiny per-object tail: a delta base can
        // represent ~99% of each sibling, so window > 0 must select deltas.
        let contents: Vec<String> = (0..6)
            .map(|i| {
                let mut body = String::new();
                for _ in 0..120 {
                    body.push_str("the quick brown fox jumps over the lazy dog\n");
                }
                body.push_str(&format!("unique tail marker {i}\n"));
                body
            })
            .collect();
        let build = |contents: &[String]| {
            contents
                .iter()
                .map(|content| Entry::from(Blob::from_content(content)))
                .collect::<Vec<_>>()
        };

        let no_delta = runtime
            .block_on(encode_pack_bytes_with_window(
                build(&contents),
                HashKind::Sha1,
                0,
            ))
            .expect("window 0 encode");
        let delta = runtime
            .block_on(encode_pack_bytes_with_window(
                build(&contents),
                HashKind::Sha1,
                10,
            ))
            .expect("window 10 encode");

        assert!(
            no_delta.len() > delta.len(),
            "window > 0 must delta-compress near-identical blobs (no-delta {} bytes vs delta {} bytes)",
            no_delta.len(),
            delta.len()
        );
        assert_eq!(&no_delta[..4], b"PACK");
        assert_eq!(&delta[..4], b"PACK");
    }

    /// Empty blobs/trees must not crash the windowed encoder. Upstream
    /// git-internal's `magic_sort` computes `content_sort_key` for path-less
    /// entries with a left shift of `(8 - len) * 8` — 64 for a 0-byte payload,
    /// a shift-overflow panic in overflow-checked builds. The writer gives
    /// empty payloads a synthetic path when deltas are enabled, so the pack
    /// encodes cleanly and still delta-compresses its non-empty neighbors.
    #[test]
    fn windowed_encoding_handles_empty_objects_without_panic() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        let mut contents: Vec<String> = (0..6)
            .map(|i| {
                let mut body = String::new();
                for _ in 0..120 {
                    body.push_str("the quick brown fox jumps over the lazy dog\n");
                }
                body.push_str(&format!("unique tail marker {i}\n"));
                body
            })
            .collect();
        // The canonical empty blob and an empty tree: common in real history.
        contents.push(String::new());
        contents.push(String::new());
        let mut entries: Vec<Entry> = contents
            .iter()
            .map(|content| Entry::from(Blob::from_content(content)))
            .collect();
        let empty_tree = crate::internal::pack_writer::tests::empty_tree_entry();
        entries.push(empty_tree);

        let no_delta = runtime
            .block_on(encode_pack_bytes_with_window(
                entries.clone(),
                HashKind::Sha1,
                0,
            ))
            .expect("window 0 encode with empty blobs");
        let delta = runtime
            .block_on(encode_pack_bytes_with_window(entries, HashKind::Sha1, 10))
            .expect("window 10 encode with empty blobs must not panic");

        assert!(
            no_delta.len() > delta.len(),
            "window > 0 must still delta-compress the non-empty blobs"
        );
        assert_eq!(&delta[..4], b"PACK");
    }

    /// Regression guard for ADR-CLH-01 / ADR-IG-01: encoding more entries than
    /// the sum of the two bounded channel capacities (1_000 + 1_000 = 2_000)
    /// must NOT deadlock. The pre-fix in-house copy fed every entry into the
    /// bounded input channel before draining the bounded output channel; past
    /// ~2 000 objects the encoder blocked writing to the full output channel
    /// while the feeder blocked sending into the full input channel — a circular
    /// wait that hung the local-path clone at "Fetching objects" (0% CPU).
    /// Wrap the encode in `tokio::time::timeout` so this test itself fails
    /// rather than hanging if the deadlock regresses.
    #[test]
    fn encode_pack_bytes_does_not_deadlock_above_channel_capacity() {
        use tokio::time::{Duration, timeout};

        set_hash_kind(HashKind::Sha1);
        // Distinct contents so the encoder sees unique objects (no spurious
        // dedup masking the channel behaviour).
        let entries: Vec<Entry> = (0..2_500)
            .map(|i| {
                let content = format!("blob-content-{i}");
                Entry::from(Blob::from_content(&content))
            })
            .collect();
        assert!(entries.len() > 2_000, "test must exceed channel capacities");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let pack = timeout(
                Duration::from_secs(30),
                encode_pack_bytes(entries, HashKind::Sha1),
            )
            .await
            .expect("encode_pack_bytes must not deadlock")
            .expect("encode large pack set");
            // A real v2 pack starts with the PACK signature.
            assert!(pack.len() >= 12, "pack has signature + header");
            assert_eq!(&pack[..4], b"PACK", "pack signature");
        });
    }

    #[test]
    fn encode_pack_stream_matches_buffered_output_and_handles_empty() {
        set_hash_kind(HashKind::Sha1);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        runtime.block_on(async {
            // Empty pack stream (total_objects == 0).
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            drop(tx);
            let mut out = encode_pack_stream(rx, 0, HashKind::Sha1, 0);
            let mut empty_pack = Vec::new();
            while let Some(chunk) = out.recv().await {
                empty_pack.extend_from_slice(&chunk.expect("empty pack chunk"));
            }
            assert_eq!(empty_pack.len(), 12 + HashKind::Sha1.size());
            assert_eq!(&empty_pack[..4], b"PACK");
            assert_eq!(u32::from_be_bytes(empty_pack[8..12].try_into().unwrap()), 0);
            let expected_hash = ObjectHash::new_for_kind(HashKind::Sha1, &empty_pack[..12]);
            assert_eq!(&empty_pack[12..], expected_hash.as_ref());

            // Non-empty stream matches `encode_pack_bytes_with_window`.
            let entries: Vec<Entry> = (0..64)
                .map(|i| Entry::from(Blob::from_content(&format!("stream-blob-{i}"))))
                .collect();
            let buffered = encode_pack_bytes_with_window(entries.clone(), HashKind::Sha1, 0)
                .await
                .expect("buffered encode");

            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let mut out = encode_pack_stream(rx, entries.len(), HashKind::Sha1, 0);
            let producer = tokio::spawn(async move {
                for entry in entries {
                    tx.send(Ok(entry)).await.expect("send entry");
                }
            });
            let mut streamed = Vec::new();
            while let Some(chunk) = out.recv().await {
                streamed.extend_from_slice(&chunk.expect("stream chunk"));
            }
            producer.await.expect("producer join");
            assert_eq!(streamed, buffered);
        });
    }

    #[test]
    fn encode_pack_stream_applies_backpressure_when_consumer_stalls() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use tokio::time::{Duration, timeout};

        set_hash_kind(HashKind::Sha1);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        runtime.block_on(async {
            let total = 1_500_usize;
            let sent = Arc::new(AtomicUsize::new(0));
            let sent_clone = Arc::clone(&sent);
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let mut out = encode_pack_stream(rx, total, HashKind::Sha1, 0);

            let producer = tokio::spawn(async move {
                for i in 0..total {
                    // Use non-trivial payloads so each encoded object produces
                    // output chunks and exercises downstream backpressure.
                    let payload = format!("backpressure-entry-{i:06}-{}", "x".repeat(512));
                    let entry = Entry::from(Blob::from_content(&payload));
                    if tx.send(Ok(entry)).await.is_err() {
                        break;
                    }
                    sent_clone.fetch_add(1, Ordering::Relaxed);
                }
            });

            // Let the producer fill the bounded channels while we do NOT drain `out`.
            tokio::time::sleep(Duration::from_millis(120)).await;
            let sent_while_stalled = sent.load(Ordering::Relaxed);
            assert!(
                sent_while_stalled < total,
                "bounded channels must stall producer under backpressure (sent {sent_while_stalled} / {total})"
            );

            // Now drain `out` and ensure encoding completes cleanly.
            let pack = timeout(Duration::from_secs(30), async {
                let mut bytes = Vec::new();
                while let Some(chunk) = out.recv().await {
                    bytes.extend_from_slice(&chunk.expect("stream chunk"));
                }
                bytes
            })
            .await
            .expect("draining pack stream must complete in budget");

            producer.await.expect("producer join");
            assert_eq!(sent.load(Ordering::Relaxed), total);
            assert_eq!(&pack[..4], b"PACK");
            assert_eq!(
                u32::from_be_bytes(pack[8..12].try_into().unwrap()) as usize,
                total
            );
        });
    }

    #[test]
    fn encode_pack_stream_aborts_on_upstream_error_and_consumer_drop() {
        use tokio::time::{Duration, timeout};

        set_hash_kind(HashKind::Sha1);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");

        runtime.block_on(async {
            // 1. Upstream error mid-stream aborts encoding and surfaces the error.
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let mut out = encode_pack_stream(rx, 100, HashKind::Sha1, 0);
            let producer = tokio::spawn(async move {
                for i in 0..3 {
                    let entry = Entry::from(Blob::from_content(&format!("ok-{i}")));
                    if tx.send(Ok(entry)).await.is_err() {
                        return;
                    }
                }
                let _ = tx
                    .send(Err(std::io::Error::other("upstream decode boom")))
                    .await;
            });

            let err = timeout(Duration::from_secs(10), async {
                while let Some(item) = out.recv().await {
                    if let Err(err) = item {
                        return Some(err);
                    }
                }
                None
            })
            .await
            .expect("upstream error must abort promptly")
            .expect("stream must surface upstream error");
            assert!(
                err.to_string().contains("upstream decode boom"),
                "unexpected error: {err}"
            );
            producer.await.expect("producer join");

            // 2. Dropping the consumer immediately cancels the encoder and closes `entry_rx`.
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let out = encode_pack_stream(rx, 10_000, HashKind::Sha1, 0);
            drop(out);
            let closed = timeout(Duration::from_secs(5), async move {
                for i in 0..10_000 {
                    let entry = Entry::from(Blob::from_content(&format!("drop-{i}")));
                    if tx.send(Ok(entry)).await.is_err() {
                        return true;
                    }
                }
                false
            })
            .await
            .expect("dropped consumer must unblock/close producer promptly");
            assert!(
                closed,
                "producer must observe closed channel after consumer drop"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn shared_repo_pack_publication_applies_final_modes_before_publish() {
        use std::os::unix::fs::PermissionsExt;

        let bytes = valid_pack_bytes();
        let temp = tempfile::tempdir().expect("temp repo");
        let dot_libra = temp.path().join(".libra");
        let pack_dir = dot_libra.join("objects/pack");
        std::fs::create_dir_all(&pack_dir).expect("create pack dir");
        std::fs::set_permissions(&pack_dir, std::fs::Permissions::from_mode(0o700))
            .expect("restrict pack dir");

        let mode_0640 = crate::utils::shared_perm::SharedMode::parse("0640").unwrap();
        crate::utils::shared_perm::set_cached_repo_shared_mode(dot_libra.clone(), Some(mode_0640));

        let published = publish_pack_bytes(&bytes, &pack_dir, HashKind::Sha1)
            .expect("publish pack in 0640 shared repo");
        let index_path = published.path.with_extension("idx");

        assert_eq!(
            std::fs::metadata(&published.path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o440,
            "published .pack must have exact shared object mode 0440"
        );
        assert_eq!(
            std::fs::metadata(&index_path).unwrap().permissions().mode() & 0o7777,
            0o440,
            "published .idx must have exact shared object mode 0440"
        );
        assert_eq!(
            std::fs::metadata(&pack_dir).unwrap().permissions().mode() & 0o7777,
            0o2750,
            "pack directory must have exact shared directory mode 02750"
        );

        crate::utils::shared_perm::clear_cached_repo_shared_mode(Some(&dot_libra));
    }

    #[test]
    fn mtimes_v1_write_and_read_roundtrip_and_rejects_corruption() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pack_bytes = valid_pack_bytes();
        let pub_pack =
            publish_pack_bytes(&pack_bytes, dir.path(), HashKind::Sha1).expect("publish test pack");
        let idx_path = pub_pack.path.with_extension("idx");
        let idx_bytes = std::fs::read(&idx_path).expect("read idx");
        let (hashes, _) = super::parse_idx_hashes_and_pack_checksum(&idx_bytes, HashKind::Sha1)
            .expect("parse idx");
        assert_eq!(hashes.len(), 1);

        let mut mtimes = std::collections::HashMap::new();
        mtimes.insert(hashes[0], 1_700_000_123_u32);
        let written = super::write_mtimes_file(
            &pub_pack.path,
            &idx_path,
            &mtimes,
            1_700_000_000_u32,
            HashKind::Sha1,
        )
        .expect("write .mtimes");
        assert_eq!(written.object_count, 1);
        let raw = std::fs::read(&written.path).expect("read .mtimes");
        // 12-byte header + 1*4-byte mtime + 20-byte pack checksum + 20-byte file checksum = 56
        assert_eq!(raw.len(), 56);
        assert_eq!(&raw[0..4], b"MTME");
        assert_eq!(u32::from_be_bytes(raw[4..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_be_bytes(raw[8..12].try_into().unwrap()), 1);

        let parsed = super::read_mtimes_file(&written.path, &idx_path, HashKind::Sha1)
            .expect("read back .mtimes");
        assert_eq!(parsed.get(&hashes[0]).copied(), Some(1_700_000_123_u32));

        // Corrupt trailing checksum -> rejected.
        let mut corrupted = raw;
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        std::fs::write(&written.path, &corrupted).expect("corrupt .mtimes");
        assert!(super::read_mtimes_file(&written.path, &idx_path, HashKind::Sha1).is_err());
    }

    #[test]
    fn read_mtimes_file_rejects_oversized_mtimes_and_idx_before_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pack_bytes = valid_pack_bytes();
        let pub_pack =
            publish_pack_bytes(&pack_bytes, dir.path(), HashKind::Sha1).expect("publish test pack");
        let idx_path = pub_pack.path.with_extension("idx");
        let mtimes_path = pub_pack.path.with_extension("mtimes");

        // Create a sparse 2 GiB `.mtimes` sidecar (zero disk blocks allocated) and verify
        // `read_mtimes_file` rejects it immediately from metadata length without reading/OOM.
        let oversized_len = 2 * 1024 * 1024 * 1024_u64;
        let sparse_mtimes = std::fs::File::create(&mtimes_path).expect("create sparse .mtimes");
        sparse_mtimes
            .set_len(oversized_len)
            .expect("set sparse .mtimes length");
        drop(sparse_mtimes);

        let err = super::read_mtimes_file(&mtimes_path, &idx_path, HashKind::Sha1)
            .expect_err("oversized .mtimes must fail closed before reading");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("does not match expected 56"),
            "unexpected error: {err}"
        );

        // Also verify an oversized `.idx` exceeding `MAX_IDX_FILE_BYTES` fails closed before reading.
        let oversized_idx_path = dir.path().join("oversized.idx");
        let sparse_idx = std::fs::File::create(&oversized_idx_path).expect("create sparse .idx");
        sparse_idx
            .set_len(super::MAX_IDX_FILE_BYTES + 1)
            .expect("set sparse .idx length");
        drop(sparse_idx);

        let err = super::read_mtimes_file(&mtimes_path, &oversized_idx_path, HashKind::Sha1)
            .expect_err("oversized .idx must fail closed before reading");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("exceeds maximum limit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn mtimes_object_count_limit_and_fallible_map_allocation_fail_closed() {
        // 1. Exact cap is accepted; cap + 1 fails closed with InvalidData.
        super::validate_mtimes_object_count(super::MAX_MTIMES_OBJECTS)
            .expect("exact MAX_MTIMES_OBJECTS must be accepted");
        let over_count = super::MAX_MTIMES_OBJECTS + 1;
        let err = super::validate_mtimes_object_count(over_count)
            .expect_err("object count above MAX_MTIMES_OBJECTS must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("exceeds maximum limit"),
            "unexpected error: {err}"
        );

        // 2. `allocate_mtimes_map` rejects object counts above `MAX_MTIMES_OBJECTS`
        //    cleanly without panicking/aborting, and succeeds for small counts.
        let alloc_err = super::allocate_mtimes_map(over_count)
            .expect_err("allocate_mtimes_map above cap must fail closed");
        assert_eq!(alloc_err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            alloc_err.to_string().contains("exceeds maximum limit"),
            "unexpected error: {alloc_err}"
        );
        let small_map = super::allocate_mtimes_map(16).expect("small mtimes map allocates");
        assert!(small_map.capacity() >= 16);

        // 3. A v2 `.idx` declaring more than `MAX_MTIMES_OBJECTS` objects in its
        //    fanout table fails closed cleanly before allocating entries or reading `.mtimes`.
        let mut fake_v2_idx = Vec::with_capacity(8 + 256 * 4 + 40);
        fake_v2_idx.extend_from_slice(&[0xff, b't', b'O', b'c']);
        fake_v2_idx.extend_from_slice(&2u32.to_be_bytes());
        for i in 0..255u32 {
            fake_v2_idx.extend_from_slice(&i.to_be_bytes());
        }
        fake_v2_idx.extend_from_slice(&(over_count as u32).to_be_bytes());
        fake_v2_idx.extend_from_slice(&[0u8; 40]);

        let parse_err = super::parse_idx_hashes_and_pack_checksum(&fake_v2_idx, HashKind::Sha1)
            .expect_err("v2 idx exceeding MAX_MTIMES_OBJECTS must fail closed");
        assert_eq!(parse_err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            parse_err.to_string().contains("exceeds maximum limit"),
            "unexpected error: {parse_err}"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let idx_path = dir.path().join("huge-fanout.idx");
        let mtimes_path = dir.path().join("missing.mtimes");
        std::fs::write(&idx_path, &fake_v2_idx).expect("write fake v2 idx");
        let read_err = super::read_mtimes_file(&mtimes_path, &idx_path, HashKind::Sha1)
            .expect_err("read_mtimes_file must fail closed before opening .mtimes");
        assert_eq!(read_err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            read_err.to_string().contains("exceeds maximum limit"),
            "unexpected error: {read_err}"
        );
    }
}
