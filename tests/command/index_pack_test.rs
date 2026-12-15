//! Tests pack index generation validating offsets, CRC32, fanout tables, and trailer hashes.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{
    collections::HashMap,
    fs,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash, get_hash_kind, set_hash_kind_for_test},
    internal::{
        metadata::{EntryMeta, MetaAttached},
        object::blob::Blob,
        pack::{Pack, encode::PackEncoder, entry::Entry},
    },
    utils::HashAlgorithm,
};
use libra::command::index_pack::{build_index_v1, build_index_v2};
use serial_test::serial;
use sha1::{Digest, Sha1};
use tempfile::tempdir;
use tokio::sync::mpsc;

use super::{
    assert_cli_success, configure_identity_via_cli, init_repo_via_cli, parse_cli_error_stderr,
    parse_json_stdout, run_libra_command, run_libra_command_with_stdin,
};

/// Expected pack contents for validation
#[derive(Debug)]
struct ExpectedEntry {
    offset: u64,
    crc32: u32,
}

/// Expected pack contents for validation
#[derive(Debug)]
struct ExpectedPack {
    pack_hash: ObjectHash,
    entries: HashMap<ObjectHash, ExpectedEntry>,
}

/// Parsed index version 1 contents
#[derive(Debug)]
struct ParsedIdxEntryV1 {
    hash: ObjectHash,
    offset: u64,
}

/// Parsed index version 1 contents
#[derive(Debug)]
struct ParsedIdxV1 {
    fanout: [u32; 256],
    entries: Vec<ParsedIdxEntryV1>,
    pack_hash: ObjectHash,
    idx_hash: [u8; 20],
}

/// Parsed index version 2 contents
#[derive(Debug)]
struct ParsedIdxEntryV2 {
    hash: ObjectHash,
    crc32: u32,
    offset: u64,
}

/// Parsed index version 2 contents
#[derive(Debug)]
struct ParsedIdxV2 {
    fanout: [u32; 256],
    entries: Vec<ParsedIdxEntryV2>,
    pack_hash: ObjectHash,
    idx_hash: Vec<u8>,
    idx_hash_basis_len: usize,
}

/// Returns the path to the directory containing test pack files
fn packs_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("./tests/data/packs")
}

/// Finds a pack file in the test packs directory by its prefix
fn find_pack(prefix: &str) -> PathBuf {
    let dir = packs_dir();
    let mut matches = Vec::new();
    for entry in fs::read_dir(&dir).expect("read packs dir failed") {
        let entry = entry.expect("dir entry error");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix) && name.ends_with(".pack") {
            matches.push(entry.path());
        }
    }
    match matches.len() {
        0 => panic!("pack with prefix `{prefix}` not found in {:?}", dir),
        1 => matches.remove(0),
        _ => panic!("multiple packs with prefix `{prefix}` found in {:?}", dir),
    }
}

/// Copies a pack file to a temporary directory for testing
fn copy_pack_to_temp(prefix: &str) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let pack_src = find_pack(prefix);
    let dir = tempdir()?;
    let file_name = pack_src
        .file_name()
        .expect("pack file should have a filename");
    let pack_dst = dir.path().join(file_name);
    fs::copy(&pack_src, &pack_dst)?;
    Ok((dir, pack_dst))
}

/// Decode a pack file to extract expected entries and pack hash
fn decode_pack_expected(pack_path: &Path, kind: HashKind) -> Result<ExpectedPack, GitError> {
    let _guard = set_hash_kind_for_test(kind);
    let file = fs::File::open(pack_path)?;
    let mut reader = BufReader::new(file);
    let entries = Arc::new(Mutex::new(Vec::new()));
    let entries_clone = entries.clone();

    let tmp_path = pack_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut pack = Pack::new(Some(2), Some(64 * 1024 * 1024), Some(tmp_path), true);
    pack.decode(
        &mut reader,
        move |entry: MetaAttached<Entry, EntryMeta>| {
            entries_clone.lock().unwrap().push(entry);
        },
        None::<fn(ObjectHash)>,
    )?;

    let entries = Arc::try_unwrap(entries).unwrap().into_inner().unwrap();
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries {
        let offset = entry.meta.pack_offset.ok_or_else(|| {
            GitError::ConversionError("missing pack offset in entry meta".to_string())
        })?;
        let crc32 = entry
            .meta
            .crc32
            .ok_or_else(|| GitError::ConversionError("missing crc32 in entry meta".to_string()))?;
        map.insert(
            entry.inner.hash,
            ExpectedEntry {
                offset: offset as u64,
                crc32,
            },
        );
    }

    Ok(ExpectedPack {
        pack_hash: pack.signature,
        entries: map,
    })
}

#[test]
fn test_index_pack_cli_missing_file_returns_fatal_128() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let missing_pack = repo.path().join("missing.pack");
    let output = run_libra_command(&["index-pack", missing_pack.to_str().unwrap()], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-IO-001");
    assert_eq!(
        stderr,
        format!(
            "fatal: could not open '{}' for reading: No such file or directory\nError-Code: LBR-IO-001",
            missing_pack.display()
        )
    );
}

#[test]
#[serial(cwd)]
fn test_index_pack_json_output_reports_generated_index() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let (_pack_dir, pack_path) = copy_pack_to_temp("small-sha1").expect("failed to stage pack");
    let output = run_libra_command(
        &["index-pack", pack_path.to_str().unwrap(), "--json"],
        repo.path(),
    );

    assert_cli_success(&output, "index-pack --json should succeed");
    let json = parse_json_stdout(&output);
    let index_file = json["data"]["index_file"]
        .as_str()
        .expect("index_file should be present");

    assert_eq!(json["command"], "index-pack");
    assert_eq!(
        json["data"]["pack_file"],
        pack_path.to_string_lossy().as_ref()
    );
    assert_eq!(json["data"]["index_version"], 1);
    assert!(
        Path::new(index_file).exists(),
        "generated index file should exist"
    );
}

/// Compute fanout table from sorted hashes
fn compute_fanout<'a, I>(hashes: I) -> [u32; 256]
where
    I: IntoIterator<Item = &'a ObjectHash>,
{
    let mut fanout = [0u32; 256];
    for hash in hashes {
        fanout[hash.as_ref()[0] as usize] += 1;
    }
    for i in 1..fanout.len() {
        fanout[i] += fanout[i - 1];
    }
    fanout
}

/// Assert that hashes are sorted in ascending order
fn assert_sorted_hashes(hashes: &[ObjectHash]) {
    for pair in hashes.windows(2) {
        assert!(
            pair[0] <= pair[1],
            "hashes are not sorted: {} > {}",
            pair[0],
            pair[1]
        );
    }
}

/// Parse index version 1 from bytes
fn parse_idx_v1(bytes: &[u8]) -> ParsedIdxV1 {
    const ENTRY_SIZE: usize = 4 + 20;
    const TRAILER_SIZE: usize = 20 + 20;
    let mut cursor = 0usize;
    assert!(bytes.len() >= 256 * 4 + TRAILER_SIZE, "idx v1 is too short");

    let mut fanout = [0u32; 256];
    for (i, bucket) in fanout.iter_mut().enumerate() {
        let start = cursor + i * 4;
        let end = start + 4;
        *bucket = u32::from_be_bytes(bytes[start..end].try_into().unwrap());
    }
    cursor += 256 * 4;

    let object_count = fanout[255] as usize;
    let entries_end = cursor + object_count * ENTRY_SIZE;
    let trailer_end = entries_end + TRAILER_SIZE;
    assert_eq!(
        trailer_end,
        bytes.len(),
        "idx v1 length does not match object count"
    );

    let mut entries = Vec::with_capacity(object_count);
    for i in 0..object_count {
        let entry_start = cursor + i * ENTRY_SIZE;
        let offset = u32::from_be_bytes(bytes[entry_start..entry_start + 4].try_into().unwrap());
        let hash_start = entry_start + 4;
        let hash_end = hash_start + 20;
        let hash = ObjectHash::from_bytes(&bytes[hash_start..hash_end])
            .expect("failed to parse v1 entry hash");
        entries.push(ParsedIdxEntryV1 {
            hash,
            offset: offset as u64,
        });
    }

    let pack_hash_start = entries_end;
    let pack_hash_end = pack_hash_start + 20;
    let idx_hash_start = pack_hash_end;
    let idx_hash_end = idx_hash_start + 20;
    let pack_hash = ObjectHash::from_bytes(&bytes[pack_hash_start..pack_hash_end])
        .expect("failed to parse v1 pack hash");
    let idx_hash: [u8; 20] = bytes[idx_hash_start..idx_hash_end]
        .try_into()
        .expect("failed to parse v1 idx hash");

    ParsedIdxV1 {
        fanout,
        entries,
        pack_hash,
        idx_hash,
    }
}

/// Parse index version 2 from bytes
fn parse_idx_v2(bytes: &[u8], kind: HashKind) -> ParsedIdxV2 {
    let hash_len = kind.size();
    assert!(
        bytes.len() >= 8 + 256 * 4 + hash_len * 2,
        "idx v2 is too short"
    );
    assert_eq!(&bytes[0..4], &[0xFF, 0x74, 0x4F, 0x63], "idx magic");
    let version = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    assert_eq!(version, 2, "idx version must be 2");

    let mut cursor = 8usize;
    let mut fanout = [0u32; 256];
    for (i, bucket) in fanout.iter_mut().enumerate() {
        let start = cursor + i * 4;
        let end = start + 4;
        *bucket = u32::from_be_bytes(bytes[start..end].try_into().unwrap());
    }
    cursor += 256 * 4;

    let object_count = fanout[255] as usize;
    let names_end = cursor + object_count * hash_len;
    assert!(names_end <= bytes.len(), "idx v2 names are truncated");
    let names = &bytes[cursor..names_end];
    cursor = names_end;

    let crc_end = cursor + object_count * 4;
    assert!(crc_end <= bytes.len(), "idx v2 crc32 are truncated");
    let crcs = &bytes[cursor..crc_end];
    cursor = crc_end;

    let offsets_end = cursor + object_count * 4;
    assert!(offsets_end <= bytes.len(), "idx v2 offsets are truncated");
    let offsets = &bytes[cursor..offsets_end];
    cursor = offsets_end;

    let (offset_chunks, offset_remainder) = offsets.as_chunks::<4>();
    assert!(offset_remainder.is_empty(), "idx v2 offsets are truncated");
    let large_count = offset_chunks
        .iter()
        .filter(|raw| u32::from_be_bytes(**raw) & 0x8000_0000 != 0)
        .count();
    let large_offsets_end = cursor + large_count * 8;
    assert!(
        large_offsets_end + hash_len * 2 <= bytes.len(),
        "idx v2 large offsets or trailer are truncated"
    );
    let mut large_offsets = Vec::with_capacity(large_count);
    let (large_offset_chunks, large_offset_remainder) =
        bytes[cursor..large_offsets_end].as_chunks::<8>();
    assert!(
        large_offset_remainder.is_empty(),
        "idx v2 large offsets are truncated"
    );
    for chunk in large_offset_chunks {
        large_offsets.push(u64::from_be_bytes(*chunk));
    }
    cursor = large_offsets_end;

    let pack_hash_start = cursor;
    let pack_hash_end = pack_hash_start + hash_len;
    let idx_hash_end = pack_hash_end + hash_len;
    assert_eq!(
        idx_hash_end,
        bytes.len(),
        "idx v2 has unexpected trailing bytes"
    );
    let pack_hash = ObjectHash::from_bytes(&bytes[pack_hash_start..pack_hash_end])
        .expect("failed to parse v2 pack hash");
    let idx_hash = bytes[pack_hash_end..idx_hash_end].to_vec();
    assert_eq!(idx_hash.len(), hash_len, "idx v2 hash length mismatch");

    let mut entries = Vec::with_capacity(object_count);
    for i in 0..object_count {
        let hash_start = i * hash_len;
        let hash_end = hash_start + hash_len;
        let hash = ObjectHash::from_bytes(&names[hash_start..hash_end])
            .expect("failed to parse v2 entry hash");
        let crc_start = i * 4;
        let crc32 = u32::from_be_bytes(crcs[crc_start..crc_start + 4].try_into().unwrap());
        let offset_start = i * 4;
        let raw = u32::from_be_bytes(offsets[offset_start..offset_start + 4].try_into().unwrap());
        let offset = if raw & 0x8000_0000 == 0 {
            raw as u64
        } else {
            let idx = (raw & 0x7FFF_FFFF) as usize;
            large_offsets[idx]
        };
        entries.push(ParsedIdxEntryV2 {
            hash,
            crc32,
            offset,
        });
    }

    ParsedIdxV2 {
        fanout,
        entries,
        pack_hash,
        idx_hash,
        idx_hash_basis_len: pack_hash_end,
    }
}

/// Returns the index v1 hash from the given bytes
fn compute_idx_v1_hash(bytes: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    let end = bytes.len().checked_sub(20).expect("idx v1 too short");
    hasher.update(&bytes[..end]);
    hasher.finalize().into()
}

/// Returns the index v2 hash from the given bytes
fn compute_idx_v2_hash(bytes: &[u8], basis_len: usize) -> Vec<u8> {
    assert!(basis_len <= bytes.len(), "idx v2 hash basis out of range");
    let mut hasher = HashAlgorithm::new();
    hasher.update(&bytes[..basis_len]);
    hasher.finalize()
}
/// Encode entries to pack bytes
async fn encode_entries_to_pack_bytes(entries: Vec<Entry>) -> Result<Vec<u8>, GitError> {
    assert!(!entries.is_empty(), "encode requires at least one entry");
    let (pack_tx, mut pack_rx) = mpsc::channel::<Vec<u8>>(128);
    let (entry_tx, entry_rx) = mpsc::channel::<MetaAttached<Entry, EntryMeta>>(entries.len());
    let kind = get_hash_kind();
    let mut encoder = PackEncoder::new_with_hash_kind(kind, entries.len(), 0, pack_tx);
    let encode_handle = tokio::spawn(async move { encoder.encode(entry_rx).await });

    for entry in entries {
        entry_tx
            .send(MetaAttached {
                inner: entry,
                meta: EntryMeta::new(),
            })
            .await
            .map_err(|e| GitError::PackEncodeError(format!("send entry failed: {e}")))?;
    }
    drop(entry_tx);

    let mut pack_bytes = Vec::new();
    while let Some(chunk) = pack_rx.recv().await {
        pack_bytes.extend_from_slice(&chunk);
    }

    let encode_result = encode_handle
        .await
        .map_err(|e| GitError::PackEncodeError(format!("pack encoder task join error: {e}")))?;
    encode_result?;
    Ok(pack_bytes)
}

/// Assert index v1 matches expected pack contents
fn assert_index_v1_for_pack(prefix: &str) -> Result<(), GitError> {
    let _guard = set_hash_kind_for_test(HashKind::Sha1);
    let (tmp_dir, pack_path) = copy_pack_to_temp(prefix)?;
    let index_path = tmp_dir.path().join("out.idx");
    build_index_v1(
        pack_path.to_str().expect("pack path should be valid"),
        index_path.to_str().expect("idx path should be valid"),
    )?;

    let expected = decode_pack_expected(&pack_path, HashKind::Sha1)?;
    let idx_bytes = fs::read(&index_path)?;
    let parsed = parse_idx_v1(&idx_bytes);

    assert_eq!(
        parsed.pack_hash, expected.pack_hash,
        "v1 pack hash mismatch for {prefix}"
    );
    assert_eq!(
        parsed.entries.len(),
        expected.entries.len(),
        "v1 entry count mismatch for {prefix}"
    );

    let parsed_hashes: Vec<ObjectHash> = parsed.entries.iter().map(|entry| entry.hash).collect();
    assert_sorted_hashes(&parsed_hashes);
    assert_eq!(
        parsed.fanout,
        compute_fanout(parsed_hashes.iter()),
        "v1 fanout mismatch for {prefix}"
    );

    for entry in &parsed.entries {
        let expected_entry = expected
            .entries
            .get(&entry.hash)
            .unwrap_or_else(|| panic!("v1 missing hash in idx: {}", entry.hash));
        assert_eq!(
            entry.offset, expected_entry.offset,
            "v1 offset mismatch for {prefix} hash {}",
            entry.hash
        );
    }

    let idx_hash = compute_idx_v1_hash(&idx_bytes);
    assert_eq!(
        parsed.idx_hash, idx_hash,
        "v1 idx hash mismatch for {prefix}"
    );
    Ok(())
}

/// Assert index v2 matches expected pack contents
fn assert_index_v2_matches_pack(
    pack_path: &Path,
    index_path: &Path,
    kind: HashKind,
    label: &str,
) -> Result<(), GitError> {
    let _guard = set_hash_kind_for_test(kind);
    let expected = decode_pack_expected(pack_path, kind)?;
    let idx_bytes = fs::read(index_path)?;
    let parsed = parse_idx_v2(&idx_bytes, kind);

    assert_eq!(
        parsed.pack_hash, expected.pack_hash,
        "v2 pack hash mismatch for {label}"
    );
    assert_eq!(
        parsed.entries.len(),
        expected.entries.len(),
        "v2 entry count mismatch for {label}"
    );

    let parsed_hashes: Vec<ObjectHash> = parsed.entries.iter().map(|entry| entry.hash).collect();
    assert_sorted_hashes(&parsed_hashes);
    assert_eq!(
        parsed.fanout,
        compute_fanout(parsed_hashes.iter()),
        "v2 fanout mismatch for {label}"
    );

    for entry in &parsed.entries {
        let expected_entry = expected
            .entries
            .get(&entry.hash)
            .unwrap_or_else(|| panic!("v2 missing hash in idx: {}", entry.hash));
        assert_eq!(
            entry.offset, expected_entry.offset,
            "v2 offset mismatch for {label} hash {}",
            entry.hash
        );
        assert_eq!(
            entry.crc32, expected_entry.crc32,
            "v2 crc32 mismatch for {label} hash {}",
            entry.hash
        );
    }

    let idx_hash = compute_idx_v2_hash(&idx_bytes, parsed.idx_hash_basis_len);
    assert_eq!(
        parsed.idx_hash, idx_hash,
        "v2 idx hash mismatch for {label}"
    );
    Ok(())
}

/// Assert index v2 matches expected pack contents
fn assert_index_v2_for_pack(prefix: &str, kind: HashKind) -> Result<(), GitError> {
    let _guard = set_hash_kind_for_test(kind);
    let (tmp_dir, pack_path) = copy_pack_to_temp(prefix)?;
    let index_path = tmp_dir.path().join("out.idx");
    build_index_v2(
        pack_path.to_str().expect("pack path should be valid"),
        index_path.to_str().expect("idx path should be valid"),
    )?;

    assert_index_v2_matches_pack(&pack_path, &index_path, kind, prefix)
}

#[test]
fn build_index_v1_small_pack_roundtrip() -> Result<(), GitError> {
    assert_index_v1_for_pack("small-sha1")
}

#[test]
fn build_index_v1_delta_pack_roundtrip() -> Result<(), GitError> {
    assert_index_v1_for_pack("ref-delta-sha1")
}

#[test]
fn build_index_v2_sha1_roundtrip() -> Result<(), GitError> {
    for prefix in ["small-sha1", "ref-delta-sha1"] {
        assert_index_v2_for_pack(prefix, HashKind::Sha1)?;
    }
    Ok(())
}

#[test]
fn build_index_v2_sha256_roundtrip() -> Result<(), GitError> {
    for prefix in ["small-sha256", "ref-delta-sha256"] {
        assert_index_v2_for_pack(prefix, HashKind::Sha256)?;
    }
    Ok(())
}

#[test]
fn build_index_v2_sha256_encode_roundtrip() -> Result<(), GitError> {
    let _guard = set_hash_kind_for_test(HashKind::Sha256);
    let entries = vec![
        Entry::from(Blob::from_content("alpha")),
        Entry::from(Blob::from_content("beta")),
        Entry::from(Blob::from_content("gamma")),
    ];

    let pack_bytes = {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(encode_entries_to_pack_bytes(entries))?
    };
    assert!(!pack_bytes.is_empty(), "encoded pack is empty");

    let tmp_dir = tempdir()?;
    let pack_path = tmp_dir.path().join("encode-sha256-small.pack");
    fs::write(&pack_path, &pack_bytes)?;
    let index_path = tmp_dir.path().join("encode-sha256-small.idx");
    build_index_v2(
        pack_path.to_str().expect("pack path should be valid"),
        index_path.to_str().expect("idx path should be valid"),
    )?;

    assert_index_v2_matches_pack(
        &pack_path,
        &index_path,
        HashKind::Sha256,
        "encode-sha256-small",
    )
}

#[test]
fn build_index_v1_rejects_sha256_hash_kind() {
    let _guard = set_hash_kind_for_test(HashKind::Sha256);
    let (tmp_dir, pack_path) = copy_pack_to_temp("small-sha256").unwrap();
    let index_path = tmp_dir.path().join("out.idx");
    let err = build_index_v1(
        pack_path.to_str().expect("pack path should be valid"),
        index_path.to_str().expect("idx path should be valid"),
    )
    .expect_err("build_index_v1 should reject sha256 hash kind");
    match err {
        GitError::InvalidPackFile(msg) => {
            assert!(
                msg.contains("Index version 1 only supports SHA-1"),
                "unexpected error message: {msg}"
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn index_pack_blake3_v2() -> Result<(), GitError> {
    let _guard = set_hash_kind_for_test(HashKind::Blake3);
    let entries = vec![
        Entry::from(Blob::from_content("blake3-alpha")),
        Entry::from(Blob::from_content("blake3-beta")),
        Entry::from(Blob::from_content("blake3-gamma")),
    ];

    let pack_bytes = {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(encode_entries_to_pack_bytes(entries))?
    };
    assert!(!pack_bytes.is_empty(), "encoded blake3 pack is empty");
    assert!(
        pack_bytes.len() >= 12 + 32,
        "blake3 pack must include a 32-byte trailer"
    );

    let tmp_dir = tempdir()?;
    let pack_path = tmp_dir.path().join("encode-blake3-small.pack");
    fs::write(&pack_path, &pack_bytes)?;
    let index_path = tmp_dir.path().join("encode-blake3-small.idx");
    build_index_v2(
        pack_path.to_str().expect("pack path should be valid"),
        index_path.to_str().expect("idx path should be valid"),
    )?;

    let idx_bytes = fs::read(&index_path)?;
    assert_eq!(&idx_bytes[0..4], &[0xFF, 0x74, 0x4F, 0x63], "idx magic");
    assert_eq!(
        u32::from_be_bytes(idx_bytes[4..8].try_into().unwrap()),
        2,
        "blake3 pack indexes are v2"
    );

    assert_index_v2_matches_pack(
        &pack_path,
        &index_path,
        HashKind::Blake3,
        "encode-blake3-small",
    )
}

// ── Issue #1046 (I1046-02 & I1046-03): pack-objects --index-version & multi-pack-index write ──

fn system_git_for_pack_verify() -> String {
    std::env::var("LIBRA_FIXED_GIT").unwrap_or_else(|_| "git".to_string())
}

fn run_git_verify_pack(idx_path: &std::path::Path, object_format: &str) -> std::process::Output {
    let git = system_git_for_pack_verify();
    let scratch = tempdir().expect("tempdir for git verify-pack");
    // Run `git verify-pack` inside a matching-format scratch repo so Git knows
    // the hash algorithm (SHA-1 vs SHA-256) when reading v1/v2 `.idx` files.
    let init = std::process::Command::new(&git)
        .args(["init", "-q", &format!("--object-format={object_format}")])
        .current_dir(scratch.path())
        .output()
        .expect("git init scratch repo");
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::process::Command::new(&git)
        .args(["verify-pack", "-v", idx_path.to_str().expect("utf8 path")])
        .current_dir(scratch.path())
        .output()
        .expect("git verify-pack")
}

fn create_pack_objects_fixture_repo(sha256: bool) -> tempfile::TempDir {
    let repo = tempdir().expect("pack-objects fixture tempdir");
    let p = repo.path();
    let init_args: &[&str] = if sha256 {
        &["init", "--object-format=sha256"]
    } else {
        &["init"]
    };
    assert_cli_success(&run_libra_command(init_args, p), "libra init");
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "a".repeat(256)).expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "first", "--no-verify"], p),
        "commit first",
    );
    fs::write(p.join("b.txt"), "b".repeat(512)).expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second",
    );
    repo
}

fn all_object_ids(repo: &std::path::Path) -> String {
    let out = run_libra_command(&["rev-list", "--objects", "--all"], repo);
    assert_cli_success(&out, "rev-list --objects --all");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn pack_objects_issue1046_index_v2_writes_pack_and_idx() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let base = ".libra/objects/pack/test-v2";
    let out = run_libra_command_with_stdin(&["pack-objects", "--index-version=2", base], p, &ids);
    assert_cli_success(&out, "pack-objects --index-version=2");
    let checksum = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let pack_path = p.join(format!("{base}-{checksum}.pack"));
    let idx_path = p.join(format!("{base}-{checksum}.idx"));
    assert!(pack_path.is_file(), "expected {}", pack_path.display());
    let idx_bytes = fs::read(&idx_path).expect("read v2 idx");
    assert!(!idx_bytes.is_empty());
    assert_eq!(&idx_bytes[0..4], &[0xff, b't', b'O', b'c']);
    assert_eq!(u32::from_be_bytes(idx_bytes[4..8].try_into().unwrap()), 2);
}

#[test]
fn pack_objects_issue1046_index_v1_git_verify() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let base = ".libra/objects/pack/test-v1";
    let out = run_libra_command_with_stdin(&["pack-objects", "--index-version=1", base], p, &ids);
    assert_cli_success(&out, "pack-objects --index-version=1");
    let checksum = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let idx_path = p.join(format!("{base}-{checksum}.idx"));
    let idx_bytes = fs::read(&idx_path).expect("read v1 idx");
    assert_ne!(
        &idx_bytes[0..4],
        &[0xff, b't', b'O', b'c'],
        "must be v1 idx"
    );
    let verify = run_git_verify_pack(&idx_path, "sha1");
    assert!(
        verify.status.success(),
        "git verify-pack v1 failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn pack_objects_issue1046_index_v2_threshold_64bit_git_verify() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let base = ".libra/objects/pack/test-v2-64";
    let out =
        run_libra_command_with_stdin(&["pack-objects", "--index-version=2,0x40", base], p, &ids);
    assert_cli_success(&out, "pack-objects --index-version=2,0x40");
    let checksum = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let idx_path = p.join(format!("{base}-{checksum}.idx"));
    let idx_bytes = fs::read(&idx_path).expect("read v2 idx");
    assert_eq!(&idx_bytes[0..4], &[0xff, b't', b'O', b'c']);

    let obj_count =
        u32::from_be_bytes(idx_bytes[8 + 255 * 4..8 + 256 * 4].try_into().unwrap()) as usize;
    let off32_start = 8 + 256 * 4 + obj_count * 20 + obj_count * 4;
    let off64_start = off32_start + obj_count * 4;
    let trailer_start = idx_bytes.len() - 40;
    assert!(
        trailer_start > off64_start,
        "expected non-empty 64-bit offset table when threshold=0x40"
    );
    let mut found_gt_0x40 = false;
    for &chunk in idx_bytes[off64_start..trailer_start].as_chunks::<8>().0 {
        let off = u64::from_be_bytes(chunk);
        if off > 0x40 {
            found_gt_0x40 = true;
        }
    }
    assert!(
        found_gt_0x40,
        "expected at least one 64-bit offset > 0x40 in large offset table"
    );

    let verify = run_git_verify_pack(&idx_path, "sha1");
    assert!(
        verify.status.success(),
        "git verify-pack v2,0x40 failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn pack_objects_issue1046_index_v2_git_verify() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let base = ".libra/objects/pack/test-v2-default";
    let out = run_libra_command_with_stdin(&["pack-objects", "--index-version=2", base], p, &ids);
    assert_cli_success(&out, "pack-objects --index-version=2");
    let checksum = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let idx_path = p.join(format!("{base}-{checksum}.idx"));
    let verify = run_git_verify_pack(&idx_path, "sha1");
    assert!(
        verify.status.success(),
        "git verify-pack v2 failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn pack_objects_issue1046_index_v1_sha256_git_verify() {
    let repo = create_pack_objects_fixture_repo(true);
    let p = repo.path();
    let ids = all_object_ids(p);
    let base = ".libra/objects/pack/test-v1-sha256";
    let out = run_libra_command_with_stdin(&["pack-objects", "--index-version=1", base], p, &ids);
    assert_cli_success(&out, "pack-objects --index-version=1 sha256");
    let checksum = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(checksum.len(), 64, "sha256 checksum should be 64 hex chars");
    let idx_path = p.join(format!("{base}-{checksum}.idx"));
    let idx_bytes = fs::read(&idx_path).expect("read sha256 v1 idx");
    assert_ne!(
        &idx_bytes[0..4],
        &[0xff, b't', b'O', b'c'],
        "must be v1 idx"
    );
    let verify = run_git_verify_pack(&idx_path, "sha256");
    assert!(
        verify.status.success(),
        "git verify-pack v1 sha256 failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn pack_objects_issue1046_stdout_writes_no_idx() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let out = run_libra_command_with_stdin(&["pack-objects", "--stdout"], p, &ids);
    assert_cli_success(&out, "pack-objects --stdout");
    assert!(out.stdout.starts_with(b"PACK"), "expected PACK stream");
    let pack_dir = p.join(".libra/objects/pack");
    if pack_dir.is_dir() {
        let idx_count = fs::read_dir(&pack_dir)
            .expect("read pack dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".idx"))
            .count();
        assert_eq!(idx_count, 0, "--stdout must not create any .idx file");
    }
}

#[test]
fn pack_objects_issue1046_stdout_single_checksum() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let base = ".libra/objects/pack/test-ck";
    let out = run_libra_command_with_stdin(&["pack-objects", "--index-version=2", base], p, &ids);
    assert_cli_success(&out, "pack-objects single checksum");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected exactly 1 line: {stdout:?}");
    assert_eq!(
        lines[0].len(),
        40,
        "expected 40-char sha1 hex: {:?}",
        lines[0]
    );
    assert!(lines[0].chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn pack_objects_issue1046_absolute_prefix_writes_pack() {
    let repo = create_pack_objects_fixture_repo(false);
    let p = repo.path();
    let ids = all_object_ids(p);
    let out_dir = tempdir().expect("external dir");
    let abs_prefix = out_dir.path().join("prefix");
    let out = run_libra_command_with_stdin(
        &[
            "pack-objects",
            "--index-version=2",
            abs_prefix.to_str().expect("utf8"),
        ],
        p,
        &ids,
    );
    assert_cli_success(&out, "pack-objects absolute prefix");
    let checksum = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let pack_path = out_dir.path().join(format!("prefix-{checksum}.pack"));
    let idx_path = out_dir.path().join(format!("prefix-{checksum}.idx"));
    assert!(pack_path.is_file(), "expected {}", pack_path.display());
    assert!(idx_path.is_file(), "expected {}", idx_path.display());
}

// ── Issue #1046 (I1046-03): multi-pack-index write ──

struct TwoPackMidxFixture {
    repo: tempfile::TempDir,
    idx1_name: String,
    idx2_name: String,
    idx1_entries: std::collections::BTreeMap<String, u64>,
    idx2_entries: std::collections::BTreeMap<String, u64>,
}

fn parse_verify_pack_entries(
    idx_path: &std::path::Path,
) -> std::collections::BTreeMap<String, u64> {
    let verify = run_git_verify_pack(idx_path, "sha1");
    assert!(
        verify.status.success(),
        "git verify-pack failed on {}: {}",
        idx_path.display(),
        String::from_utf8_lossy(&verify.stderr)
    );
    let stdout = String::from_utf8_lossy(&verify.stdout);
    let mut map = std::collections::BTreeMap::new();
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 && cols[0].len() == 40 && cols[0].chars().all(|c| c.is_ascii_hexdigit())
        {
            let offset: u64 = cols[4].parse().expect("offset col");
            map.insert(cols[0].to_string(), offset);
        }
    }
    map
}

fn create_two_pack_midx_fixture() -> TwoPackMidxFixture {
    let repo = tempdir().expect("midx fixture tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    configure_identity_via_cli(p);

    // Commit 1 -> pack1 with v1 idx
    fs::write(p.join("one.txt"), "pack-one-data\n").expect("write one.txt");
    assert_cli_success(&run_libra_command(&["add", "one.txt"], p), "add one");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], p),
        "commit one",
    );
    let ids1 = all_object_ids(p);
    let out1 = run_libra_command_with_stdin(
        &[
            "pack-objects",
            "--index-version=1",
            ".libra/objects/pack/pack1",
        ],
        p,
        &ids1,
    );
    assert_cli_success(&out1, "pack1 v1");
    let ck1 = String::from_utf8_lossy(&out1.stdout).trim().to_string();
    let idx1_name = format!("pack1-{ck1}.idx");

    // Commit 2 -> pack2 with ONLY commit2's new objects (disjoint from pack1), v2 idx
    fs::write(p.join("two.txt"), "pack-two-data\n").expect("write two.txt");
    assert_cli_success(&run_libra_command(&["add", "two.txt"], p), "add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], p),
        "commit two",
    );
    let rev2 = run_libra_command(&["rev-list", "--objects", "HEAD", "^HEAD~1"], p);
    assert_cli_success(&rev2, "rev-list commit2");
    let ids2 = String::from_utf8_lossy(&rev2.stdout).into_owned();
    let out2 = run_libra_command_with_stdin(
        &[
            "pack-objects",
            "--index-version=2",
            ".libra/objects/pack/pack2",
        ],
        p,
        &ids2,
    );
    assert_cli_success(&out2, "pack2 v2");
    let ck2 = String::from_utf8_lossy(&out2.stdout).trim().to_string();
    let idx2_name = format!("pack2-{ck2}.idx");

    let pack_dir = p.join(".libra/objects/pack");
    let idx1_entries = parse_verify_pack_entries(&pack_dir.join(&idx1_name));
    let idx2_entries = parse_verify_pack_entries(&pack_dir.join(&idx2_name));
    assert!(!idx1_entries.is_empty());
    assert!(!idx2_entries.is_empty());
    // Ensure disjoint fixtures.
    for oid in idx1_entries.keys() {
        assert!(!idx2_entries.contains_key(oid), "fixtures must be disjoint");
    }

    TwoPackMidxFixture {
        repo,
        idx1_name,
        idx2_name,
        idx1_entries,
        idx2_entries,
    }
}

/// Parse a MIDX v1 file into `(pack_names, Vec<(oid_hex, pack_name, offset)>)`.
fn parse_midx_v1(midx_path: &std::path::Path) -> (Vec<String>, Vec<(String, String, u64)>) {
    let d = fs::read(midx_path).expect("read midx");
    assert_eq!(&d[0..4], b"MIDX");
    assert_eq!(d[4], 1, "MIDX v1");
    assert_eq!(d[5], 1, "SHA-1");
    let nchunks = d[6] as usize;
    let npacks = u32::from_be_bytes(d[8..12].try_into().unwrap()) as usize;

    let mut chunks = std::collections::HashMap::new();
    for i in 0..nchunks {
        let base = 12 + i * 12;
        let id: [u8; 4] = d[base..base + 4].try_into().unwrap();
        let off = u64::from_be_bytes(d[base + 4..base + 12].try_into().unwrap()) as usize;
        let next_off = u64::from_be_bytes(d[base + 16..base + 24].try_into().unwrap()) as usize;
        chunks.insert(id, &d[off..next_off]);
    }
    let pnam = chunks[b"PNAM"];
    let mut pack_names: Vec<String> = pnam
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8(s.to_vec()).expect("utf8 pack name"))
        .collect();
    assert_eq!(pack_names.len(), npacks);

    let oidf = chunks[b"OIDF"];
    let total = u32::from_be_bytes(oidf[255 * 4..256 * 4].try_into().unwrap()) as usize;
    let oidl = chunks[b"OIDL"];
    let ooff = chunks[b"OOFF"];
    let loff = chunks.get(b"LOFF").copied();

    let mut objs = Vec::with_capacity(total);
    for i in 0..total {
        let oid = hex::encode(&oidl[i * 20..(i + 1) * 20]);
        let pack_id = u32::from_be_bytes(ooff[i * 8..i * 8 + 4].try_into().unwrap()) as usize;
        let raw_off = u32::from_be_bytes(ooff[i * 8 + 4..i * 8 + 8].try_into().unwrap());
        let off = if (raw_off & 0x8000_0000) != 0 {
            let lidx = (raw_off & 0x7fff_ffff) as usize;
            let lbytes = loff.expect("LOFF chunk");
            u64::from_be_bytes(lbytes[lidx * 8..lidx * 8 + 8].try_into().unwrap())
        } else {
            u64::from(raw_off)
        };
        objs.push((oid, pack_names[pack_id].clone(), off));
    }
    pack_names.sort();
    (pack_names, objs)
}

#[test]
fn midx_write_two_packs_creates_file() {
    let fx = create_two_pack_midx_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["multi-pack-index", "write"], p);
    assert_cli_success(&out, "multi-pack-index write");
    let midx = p.join(".libra/objects/pack/multi-pack-index");
    assert!(midx.is_file(), "expected {}", midx.display());
    let bytes = fs::read(&midx).expect("read midx");
    assert_eq!(&bytes[0..4], b"MIDX");
}

#[test]
fn midx_write_without_idx_exits_nonzero() {
    let repo = tempdir().expect("empty repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    let out = run_libra_command(&["multi-pack-index", "write"], p);
    assert!(
        !out.status.success(),
        "multi-pack-index write without any idx must exit non-zero"
    );
    assert!(!p.join(".libra/objects/pack/multi-pack-index").exists());
}

#[test]
fn midx_write_read_midx_object_count() {
    let fx = create_two_pack_midx_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["multi-pack-index", "write"], p),
        "multi-pack-index write",
    );
    let (_packs, objs) = parse_midx_v1(&p.join(".libra/objects/pack/multi-pack-index"));
    assert_eq!(
        objs.len(),
        fx.idx1_entries.len() + fx.idx2_entries.len(),
        "MIDX object count must equal sum of both disjoint packs"
    );
}

#[test]
fn midx_write_read_midx_object_mapping() {
    let fx = create_two_pack_midx_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["multi-pack-index", "write"], p),
        "multi-pack-index write",
    );
    let (_packs, objs) = parse_midx_v1(&p.join(".libra/objects/pack/multi-pack-index"));
    for (oid, pack_name, off) in objs {
        if pack_name == fx.idx1_name {
            assert_eq!(fx.idx1_entries.get(&oid), Some(&off));
        } else if pack_name == fx.idx2_name {
            assert_eq!(fx.idx2_entries.get(&oid), Some(&off));
        } else {
            panic!("unexpected pack name in MIDX: {pack_name}");
        }
    }
}

#[test]
fn midx_write_verify_pack_offsets() {
    let fx = create_two_pack_midx_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["multi-pack-index", "write"], p),
        "multi-pack-index write",
    );
    let (_packs, objs) = parse_midx_v1(&p.join(".libra/objects/pack/multi-pack-index"));
    let pack_dir = p.join(".libra/objects/pack");
    let vp1 = parse_verify_pack_entries(&pack_dir.join(&fx.idx1_name));
    let vp2 = parse_verify_pack_entries(&pack_dir.join(&fx.idx2_name));
    for (oid, pack_name, off) in objs {
        let expected = if pack_name == fx.idx1_name {
            vp1.get(&oid)
        } else {
            vp2.get(&oid)
        };
        assert_eq!(
            expected,
            Some(&off),
            "MIDX offset for {oid} in {pack_name} must match git verify-pack -v"
        );
    }
}

#[test]
fn midx_write_read_midx_exits_zero() {
    let fx = create_two_pack_midx_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["multi-pack-index", "write"], p),
        "multi-pack-index write",
    );
    let git = system_git_for_pack_verify();
    let scratch = tempdir().expect("scratch git repo for midx verify");
    let init = std::process::Command::new(&git)
        .args(["init", "-q"])
        .current_dir(scratch.path())
        .output()
        .expect("git init scratch");
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let verify = std::process::Command::new(&git)
        .args([
            "multi-pack-index",
            &format!("--object-dir={}", p.join(".libra/objects").display()),
            "verify",
        ])
        .env("GIT_OBJECT_DIRECTORY", p.join(".libra/objects"))
        .current_dir(scratch.path())
        .output()
        .expect("git multi-pack-index verify");
    assert!(
        verify.status.success(),
        "git multi-pack-index verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn midx_write_sha256_repo_fails_closed() {
    let repo = create_pack_objects_fixture_repo(true);
    let p = repo.path();
    let ids = all_object_ids(p);
    assert_cli_success(
        &run_libra_command_with_stdin(
            &[
                "pack-objects",
                "--index-version=2",
                ".libra/objects/pack/p256",
            ],
            p,
            &ids,
        ),
        "pack-objects sha256",
    );
    let out = run_libra_command(&["multi-pack-index", "write"], p);
    assert!(
        !out.status.success(),
        "multi-pack-index write on SHA-256 repo must fail closed"
    );
    assert!(!p.join(".libra/objects/pack/multi-pack-index").exists());
}

#[test]
fn midx_write_truncated_idx_fails_closed() {
    let fx = create_two_pack_midx_fixture();
    let p = fx.repo.path();
    let idx_path = p.join(".libra/objects/pack").join(&fx.idx1_name);
    let mut bytes = fs::read(&idx_path).expect("read idx");
    bytes.truncate(bytes.len() / 2);
    fs::write(&idx_path, bytes).expect("write truncated idx");

    let out = run_libra_command(&["multi-pack-index", "write"], p);
    assert!(
        !out.status.success(),
        "multi-pack-index write with truncated idx must fail closed"
    );
    assert!(!p.join(".libra/objects/pack/multi-pack-index").exists());
}
