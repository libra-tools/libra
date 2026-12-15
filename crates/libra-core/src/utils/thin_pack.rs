//! Thin-pack writer (lore.md §2.10): PACK v2 encoding with REF_DELTA
//! entries whose bases the SERVER already has — `git receive-pack` completes
//! them via `index-pack --fix-thin` (or resolves them in `unpack-objects`
//! below the unpack limit).
//!
//! The delta encoder is SELF-CONTAINED: git-internal's `delta` module
//! is PRIVATE (all items are exercised through the push thin-pack path),
//! so Libra implements the standard Git delta wire format directly, with
//! git's own conventions: copy ops carry at most 64 KiB (0x10000) per op —
//! which also keeps every op far under the 16 MiB copy-length wire ceiling —
//! and literal inserts at most 127 bytes per op. Correctness is arbitrated
//! by REAL `git index-pack`/`unpack-objects` in the L1 interop tests, not by
//! a mirror decoder.

use std::{
    collections::{HashMap, HashSet},
    io::Write,
};

use flate2::{
    Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status, write::ZlibEncoder,
};
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::object::types::ObjectType,
};

/// One pack entry: full object, or a delta against a server-known base.
pub struct ThinPackEntry {
    pub hash: ObjectHash,
    pub obj_type: ObjectType,
    pub data: Vec<u8>,
    /// `Some(base)` ⇒ `data` is a git delta stream against `base` (REF_DELTA).
    pub delta_base: Option<ObjectHash>,
}

/// Git delta wire format: `[varint base_size][varint result_size][ops...]`.
/// Block-based greedy matcher: index every 16-byte-aligned block of `base`
/// by a rolling key, extend matches bidirectionally, emit Copy ops (≤ 64 KiB
/// each) and literal Insert ops (≤ 127 bytes each).
pub fn delta_encode(base: &[u8], new: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 16;
    const MAX_COPY: usize = 0x10000;
    let mut out = Vec::with_capacity(64 + new.len() / 8);
    write_size(&mut out, base.len());
    write_size(&mut out, new.len());

    // Index base blocks (first occurrence wins — deterministic).
    let mut index: std::collections::HashMap<&[u8], usize> = std::collections::HashMap::new();
    if base.len() >= BLOCK {
        let mut pos = 0;
        while pos + BLOCK <= base.len() {
            index.entry(&base[pos..pos + BLOCK]).or_insert(pos);
            pos += BLOCK;
        }
    }

    let mut literal_start = 0usize;
    let mut cursor = 0usize;
    while cursor + BLOCK <= new.len() {
        if let Some(&base_pos) = index.get(&new[cursor..cursor + BLOCK]) {
            // Extend the match forward.
            let mut len = BLOCK;
            while base_pos + len < base.len()
                && cursor + len < new.len()
                && base[base_pos + len] == new[cursor + len]
            {
                len += 1;
            }
            // Extend backward into pending literals.
            let mut back = 0usize;
            while back < cursor - literal_start
                && back < base_pos
                && base[base_pos - back - 1] == new[cursor - back - 1]
            {
                back += 1;
            }
            let copy_from = base_pos - back;
            let copy_at = cursor - back;
            let copy_len = len + back;
            flush_literals(&mut out, &new[literal_start..copy_at]);
            let mut emitted = 0usize;
            while emitted < copy_len {
                let chunk = (copy_len - emitted).min(MAX_COPY);
                write_copy_op(&mut out, copy_from + emitted, chunk);
                emitted += chunk;
            }
            cursor = copy_at + copy_len;
            literal_start = cursor;
        } else {
            cursor += 1;
        }
    }
    flush_literals(&mut out, &new[literal_start..]);
    out
}

/// Git varint size encoding (7 bits per byte, MSB = continuation).
fn write_size(out: &mut Vec<u8>, mut size: usize) {
    loop {
        let mut byte = (size & 0x7f) as u8;
        size >>= 7;
        if size > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if size == 0 {
            break;
        }
    }
}

fn flush_literals(out: &mut Vec<u8>, mut literals: &[u8]) {
    while !literals.is_empty() {
        let chunk = literals.len().min(0x7f);
        out.push(chunk as u8);
        out.extend_from_slice(&literals[..chunk]);
        literals = &literals[chunk..];
    }
}

/// Copy op: MSB set; flag bits 0-3 select present offset bytes, 4-6 present
/// size bytes. A size of exactly 0x10000 is encoded as zero size bytes
/// (git's convention).
fn write_copy_op(out: &mut Vec<u8>, offset: usize, size: usize) {
    debug_assert!(size <= 0x10000);
    let mut instruction = 0x80u8;
    let mut payload = Vec::with_capacity(7);
    for shift in 0..4 {
        let byte = ((offset >> (8 * shift)) & 0xff) as u8;
        if byte != 0 {
            instruction |= 1 << shift;
            payload.push(byte);
        }
    }
    let encoded_size = if size == 0x10000 { 0 } else { size };
    for shift in 0..3 {
        let byte = ((encoded_size >> (8 * shift)) & 0xff) as u8;
        if byte != 0 {
            instruction |= 1 << (4 + shift);
            payload.push(byte);
        }
    }
    out.push(instruction);
    out.extend_from_slice(&payload);
}

fn pack_object_type_code(obj_type: ObjectType) -> u8 {
    match obj_type {
        ObjectType::Commit => 1,
        ObjectType::Tree => 2,
        ObjectType::Blob => 3,
        ObjectType::Tag => 4,
        _ => 3,
    }
}

/// Entry header: type in bits 4-6 of the first byte, size as 4+7·n bit varint.
fn write_entry_header(out: &mut Vec<u8>, type_code: u8, mut size: usize) {
    let mut byte = ((type_code & 0x7) << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
}

fn zlib(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

/// Compress `data` as a zlib stream directly into `out` using a fixed stack
/// buffer and fallible `try_reserve` on every emitted chunk (zero intermediate
/// heap buffer, zero infallible Vec growth).
fn compress_pack_zlib_entry_into(data: &[u8], out: &mut Vec<u8>) -> Result<(), GitError> {
    let mut compressor = Compress::new(Compression::default(), true);
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let before_in = compressor.total_in() as usize;
        let before_out = compressor.total_out() as usize;
        let flush = if before_in >= data.len() {
            FlushCompress::Finish
        } else {
            FlushCompress::None
        };
        let status = compressor
            .compress(&data[before_in..], &mut chunk, flush)
            .map_err(|err| {
                GitError::InvalidPackFile(format!("failed to compress thin-pack base: {err}"))
            })?;
        let produced = (compressor.total_out() as usize).saturating_sub(before_out);
        if produced > 0 {
            out.try_reserve(produced).map_err(|_| {
                GitError::InvalidPackFile(
                    "insufficient memory while compressing external thin-pack base".into(),
                )
            })?;
            out.extend_from_slice(&chunk[..produced]);
        }
        match status {
            Status::StreamEnd => return Ok(()),
            Status::Ok | Status::BufError => {
                let after_in = compressor.total_in() as usize;
                if produced == 0 && after_in == before_in && flush == FlushCompress::Finish {
                    return Err(GitError::InvalidPackFile(
                        "zlib compression failed to reach stream end".into(),
                    ));
                }
            }
        }
    }
}

/// Encode a complete (possibly thin) PACK v2 stream: header, entries (full
/// objects with git type/size headers; deltas as REF_DELTA/type-7 with the
/// raw base hash), and the wire-hash trailer over all preceding bytes.
pub fn encode_thin_pack(entries: &[ThinPackEntry]) -> std::io::Result<Vec<u8>> {
    let mut pack = Vec::new();
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        match &entry.delta_base {
            None => {
                write_entry_header(
                    &mut pack,
                    pack_object_type_code(entry.obj_type),
                    entry.data.len(),
                );
                pack.extend_from_slice(&zlib(&entry.data)?);
            }
            Some(base) => {
                // REF_DELTA = type 7; size = the DELTA payload length.
                write_entry_header(&mut pack, 7, entry.data.len());
                pack.extend_from_slice(&base.to_data());
                pack.extend_from_slice(&zlib(&entry.data)?);
            }
        }
    }
    // Trailer: content hash of everything so far, in the active wire kind.
    let digest = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &pack);
    pack.extend_from_slice(&digest.to_data());
    Ok(pack)
}

/// Maximum compressed thin-pack input size accepted for completion (256 MiB).
pub const MAX_THIN_PACK_INPUT_BYTES: usize = 256 * 1024 * 1024;
/// Maximum aggregate decoded bytes (inflated base objects, inflated delta
/// streams, reconstructed delta targets, and appended external base objects)
/// materialized during thin-pack completion (512 MiB).
pub const MAX_THIN_PACK_DECODED_BYTES: usize = 512 * 1024 * 1024;
/// Maximum total object count (in-pack entries plus appended external bases)
/// accepted during thin-pack completion.
pub const MAX_THIN_PACK_OBJECTS: usize = 2_000_000;

/// Explicit resource limits enforced during thin-pack completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinPackLimits {
    pub max_input_bytes: usize,
    pub max_decoded_bytes: usize,
    pub max_objects: usize,
}

impl Default for ThinPackLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: MAX_THIN_PACK_INPUT_BYTES,
            max_decoded_bytes: MAX_THIN_PACK_DECODED_BYTES,
            max_objects: MAX_THIN_PACK_OBJECTS,
        }
    }
}

fn charge_decoded_bytes(
    total: &mut usize,
    additional: usize,
    limit: usize,
) -> Result<(), GitError> {
    let next = total.checked_add(additional).ok_or_else(|| {
        GitError::InvalidPackFile(format!(
            "thin pack decoded bytes overflow limit of {limit} bytes"
        ))
    })?;
    if next > limit {
        return Err(GitError::InvalidPackFile(format!(
            "thin pack decoded bytes ({next}) exceed limit of {limit} bytes"
        )));
    }
    *total = next;
    Ok(())
}

fn compute_object_hash(
    hash_kind: HashKind,
    obj_type: ObjectType,
    data: &[u8],
) -> Result<ObjectHash, GitError> {
    ObjectHash::from_type_and_data_for_kind(hash_kind, obj_type, data).map_err(|err| {
        GitError::InvalidPackFile(format!("failed to hash {obj_type} object: {err}"))
    })
}

/// Apply a Git delta instruction stream (`[varint base_size][varint result_size][ops...]`)
/// onto `base` with strict bounds checks (zero panics on malformed/adversarial deltas).
pub fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, GitError> {
    apply_git_delta_with_limit(base, delta, MAX_THIN_PACK_DECODED_BYTES)
}

fn apply_git_delta_with_limit(
    base: &[u8],
    delta: &[u8],
    max_result_bytes: usize,
) -> Result<Vec<u8>, GitError> {
    fn read_varint(data: &[u8], cursor: &mut usize) -> Result<usize, GitError> {
        let mut size = 0usize;
        let mut shift = 0u32;
        loop {
            let byte = *data
                .get(*cursor)
                .ok_or_else(|| GitError::InvalidPackFile("truncated delta header varint".into()))?;
            *cursor += 1;
            if shift >= usize::BITS {
                return Err(GitError::InvalidPackFile(
                    "delta size varint overflow".into(),
                ));
            }
            size |= ((byte & 0x7f) as usize)
                .checked_shl(shift)
                .ok_or_else(|| GitError::InvalidPackFile("delta size varint overflow".into()))?;
            if byte & 0x80 == 0 {
                return Ok(size);
            }
            shift += 7;
        }
    }

    let mut cursor = 0usize;
    let expected_base_size = read_varint(delta, &mut cursor)?;
    if expected_base_size != base.len() {
        return Err(GitError::InvalidPackFile(format!(
            "delta base size mismatch: delta expects {expected_base_size}, base has {}",
            base.len()
        )));
    }
    let expected_result_size = read_varint(delta, &mut cursor)?;
    if expected_result_size > max_result_bytes {
        return Err(GitError::InvalidPackFile(format!(
            "delta target size {expected_result_size} exceeds safety cap of {max_result_bytes} bytes"
        )));
    }

    let mut out = Vec::new();
    out.try_reserve(expected_result_size.min(1024 * 1024))
        .map_err(|_| {
            GitError::InvalidPackFile("insufficient memory to allocate delta target buffer".into())
        })?;
    while cursor < delta.len() {
        let instruction = delta[cursor];
        cursor += 1;
        if instruction & 0x80 != 0 {
            let mut offset = 0usize;
            for shift in 0..4 {
                if instruction & (1 << shift) != 0 {
                    let b = *delta.get(cursor).ok_or_else(|| {
                        GitError::InvalidPackFile("truncated delta copy offset".into())
                    })?;
                    cursor += 1;
                    offset |= (b as usize) << (8 * shift);
                }
            }
            let mut size = 0usize;
            for shift in 0..3 {
                if instruction & (1 << (4 + shift)) != 0 {
                    let b = *delta.get(cursor).ok_or_else(|| {
                        GitError::InvalidPackFile("truncated delta copy size".into())
                    })?;
                    cursor += 1;
                    size |= (b as usize) << (8 * shift);
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let end = offset
                .checked_add(size)
                .ok_or_else(|| GitError::InvalidPackFile("delta copy range overflow".into()))?;
            if end > base.len() {
                return Err(GitError::InvalidPackFile(format!(
                    "delta copy [{offset}..{end}] exceeds base length {}",
                    base.len()
                )));
            }
            if out.len().saturating_add(size) > expected_result_size {
                return Err(GitError::InvalidPackFile(
                    "delta output exceeds declared result size".into(),
                ));
            }
            out.try_reserve(size).map_err(|_| {
                GitError::InvalidPackFile("insufficient memory while applying delta copy".into())
            })?;
            out.extend_from_slice(&base[offset..end]);
        } else if instruction != 0 {
            let len = instruction as usize;
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| GitError::InvalidPackFile("delta literal length overflow".into()))?;
            if end > delta.len() {
                return Err(GitError::InvalidPackFile(
                    "truncated delta literal insert".into(),
                ));
            }
            if out.len().saturating_add(len) > expected_result_size {
                return Err(GitError::InvalidPackFile(
                    "delta output exceeds declared result size".into(),
                ));
            }
            out.try_reserve(len).map_err(|_| {
                GitError::InvalidPackFile("insufficient memory while applying delta literal".into())
            })?;
            out.extend_from_slice(&delta[cursor..end]);
            cursor = end;
        } else {
            return Err(GitError::InvalidPackFile(
                "reserved delta opcode 0x00 encountered".into(),
            ));
        }
    }

    if out.len() != expected_result_size {
        return Err(GitError::InvalidPackFile(format!(
            "delta result size mismatch: got {}, expected {expected_result_size}",
            out.len()
        )));
    }
    Ok(out)
}

fn decompress_pack_zlib_entry(
    input: &[u8],
    expected_size: usize,
    max_bytes: usize,
) -> Result<(Vec<u8>, usize), GitError> {
    if expected_size > max_bytes {
        return Err(GitError::InvalidPackFile(format!(
            "pack entry size {expected_size} exceeds safety cap of {max_bytes} bytes"
        )));
    }
    let mut decompressor = Decompress::new(true);
    let mut output = Vec::new();
    output
        .try_reserve(expected_size.min(64 * 1024))
        .map_err(|_| {
            GitError::InvalidPackFile("insufficient memory to allocate pack entry buffer".into())
        })?;
    let mut chunk = [0u8; 16 * 1024];

    loop {
        let before_in = decompressor.total_in() as usize;
        let before_out = decompressor.total_out() as usize;
        let status = decompressor
            .decompress(&input[before_in..], &mut chunk, FlushDecompress::None)
            .map_err(|err| {
                GitError::InvalidPackFile(format!("corrupt zlib entry in pack: {err}"))
            })?;
        let produced = (decompressor.total_out() as usize).saturating_sub(before_out);
        if produced > 0 {
            if output.len().saturating_add(produced) > expected_size {
                return Err(GitError::InvalidPackFile(format!(
                    "pack entry inflated past declared size {expected_size}"
                )));
            }
            output.try_reserve(produced).map_err(|_| {
                GitError::InvalidPackFile("insufficient memory while inflating pack entry".into())
            })?;
            output.extend_from_slice(&chunk[..produced]);
        }
        match status {
            Status::StreamEnd => {
                let consumed = decompressor.total_in() as usize;
                if output.len() != expected_size {
                    return Err(GitError::InvalidPackFile(format!(
                        "pack entry inflated to {} bytes, expected {expected_size}",
                        output.len()
                    )));
                }
                return Ok((output, consumed));
            }
            Status::Ok | Status::BufError => {
                let after_in = decompressor.total_in() as usize;
                if produced == 0 && after_in == before_in {
                    return Err(GitError::InvalidPackFile(
                        "truncated zlib stream in pack entry".into(),
                    ));
                }
            }
        }
    }
}

enum DeltaBaseSpec {
    Offset(usize),
    Ref(ObjectHash),
}

struct PendingThinDelta {
    entry_offset: usize,
    base: DeltaBaseSpec,
    delta: Vec<u8>,
}

struct ResolvedThinObject {
    obj_type: ObjectType,
    data: Vec<u8>,
}

/// Complete a thin PACK v2 stream in memory (`git index-pack --stdin --fix-thin`).
///
/// Inspects every entry in `pack_bytes` (validating the PACK header, entry
/// streams, and trailing pack checksum). Whenever `REF_DELTA` (or transitive
/// `OFS_DELTA`/`REF_DELTA`) entries depend on base objects absent from the
/// pack, loads those base objects via `load_base`, verifies their hashes,
/// appends them to the pack body, increments the 4-byte pack object count
/// header, and recomputes the trailing pack checksum.
///
/// Returns `Ok(None)` when the pack is already self-contained (zero external
/// bases needed), or `Ok(Some(completed_bytes))` when one or more external base
/// objects were appended. Fails closed if any external base is missing, the
/// pack stream is malformed, or default safety limits are exceeded.
pub fn complete_thin_pack_bytes<F>(
    pack_bytes: &[u8],
    hash_kind: HashKind,
    mut load_base: F,
) -> Result<Option<Vec<u8>>, GitError>
where
    F: FnMut(&ObjectHash) -> Result<(ObjectType, Vec<u8>), GitError>,
{
    complete_thin_pack_bytes_with_limits(
        pack_bytes,
        hash_kind,
        ThinPackLimits::default(),
        move |oid| load_base(oid),
    )
}

/// Complete a thin PACK v2 stream in memory under explicit [`ThinPackLimits`].
pub fn complete_thin_pack_bytes_with_limits<F>(
    pack_bytes: &[u8],
    hash_kind: HashKind,
    limits: ThinPackLimits,
    mut load_base: F,
) -> Result<Option<Vec<u8>>, GitError>
where
    F: FnMut(&ObjectHash) -> Result<(ObjectType, Vec<u8>), GitError>,
{
    complete_thin_pack_bytes_with_limits_and_budget(
        pack_bytes,
        hash_kind,
        limits,
        move |oid, _remaining_decoded_bytes| load_base(oid),
    )
}

/// Internal entry point passing the remaining decoded-byte budget into
/// `load_base` so storage callers can bound external base reads before
/// materializing payloads.
pub(crate) fn complete_thin_pack_bytes_with_limits_and_budget<F>(
    pack_bytes: &[u8],
    hash_kind: HashKind,
    limits: ThinPackLimits,
    mut load_base: F,
) -> Result<Option<Vec<u8>>, GitError>
where
    F: FnMut(&ObjectHash, usize) -> Result<(ObjectType, Vec<u8>), GitError>,
{
    if pack_bytes.len() > limits.max_input_bytes {
        return Err(GitError::InvalidPackFile(format!(
            "thin pack input size {} exceeds limit of {} bytes",
            pack_bytes.len(),
            limits.max_input_bytes
        )));
    }

    let hash_len = hash_kind.size();
    if pack_bytes.len() < 12 + hash_len {
        return Err(GitError::InvalidPackFile(
            "pack stream is too short for PACK header and checksum trailer".into(),
        ));
    }
    if &pack_bytes[0..4] != b"PACK" {
        return Err(GitError::InvalidPackFile(
            "invalid pack header signature (expected 'PACK')".into(),
        ));
    }
    let version = u32::from_be_bytes([pack_bytes[4], pack_bytes[5], pack_bytes[6], pack_bytes[7]]);
    if version != 2 && version != 3 {
        return Err(GitError::InvalidPackFile(format!(
            "unsupported pack version {version}"
        )));
    }
    let object_count =
        u32::from_be_bytes([pack_bytes[8], pack_bytes[9], pack_bytes[10], pack_bytes[11]]);
    if (object_count as usize) > limits.max_objects {
        return Err(GitError::InvalidPackFile(format!(
            "thin pack object count {object_count} exceeds limit of {} objects",
            limits.max_objects
        )));
    }

    let body_end = pack_bytes.len() - hash_len;
    let expected_trailer = ObjectHash::new_for_kind(hash_kind, &pack_bytes[..body_end]);
    let actual_trailer = ObjectHash::from_bytes(&pack_bytes[body_end..])
        .map_err(|err| GitError::InvalidPackFile(format!("invalid pack trailer hash: {err}")))?;
    if expected_trailer != actual_trailer {
        return Err(GitError::InvalidPackFile(format!(
            "pack checksum mismatch: expected {expected_trailer}, got {actual_trailer}"
        )));
    }

    // Every pack entry consumes at least 2 bytes (1-byte header + zlib data),
    // so cap header-driven reservations against both the body length and 65_536
    // and reserve fallibly so hostile headers never panic with OOM.
    let initial_cap = (object_count as usize)
        .min(body_end.saturating_sub(12) / 2)
        .min(65_536);

    let mut pos = 12usize;
    let mut resolved_objects: Vec<ResolvedThinObject> = Vec::new();
    resolved_objects.try_reserve(initial_cap).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory to allocate thin-pack object table".into())
    })?;
    let mut resolved_by_offset: HashMap<usize, usize> = HashMap::new();
    resolved_by_offset.try_reserve(initial_cap).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory to allocate thin-pack offset index".into())
    })?;
    let mut resolved_by_oid: HashMap<ObjectHash, usize> = HashMap::new();
    resolved_by_oid.try_reserve(initial_cap).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory to allocate thin-pack oid index".into())
    })?;
    let mut in_pack_oids: HashSet<ObjectHash> = HashSet::new();
    in_pack_oids.try_reserve(initial_cap).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory to allocate thin-pack oid set".into())
    })?;
    let mut pending: Vec<PendingThinDelta> = Vec::new();
    let mut total_decoded_bytes = 0usize;
    let mut total_objects = object_count as usize;

    for _ in 0..object_count {
        if pos >= body_end {
            return Err(GitError::InvalidPackFile(
                "unexpected EOF while parsing pack entries".into(),
            ));
        }
        let entry_offset = pos;
        let mut b = pack_bytes[pos];
        pos += 1;
        let type_code = (b >> 4) & 0x07;
        let mut size = (b & 0x0f) as usize;
        let mut shift = 4u32;
        while b & 0x80 != 0 {
            if pos >= body_end {
                return Err(GitError::InvalidPackFile(
                    "truncated pack entry header".into(),
                ));
            }
            b = pack_bytes[pos];
            pos += 1;
            if shift >= usize::BITS {
                return Err(GitError::InvalidPackFile(
                    "pack entry size varint overflow".into(),
                ));
            }
            size |= ((b & 0x7f) as usize)
                .checked_shl(shift)
                .ok_or_else(|| GitError::InvalidPackFile("pack entry size overflow".into()))?;
            shift += 7;
        }

        let remaining_decoded = limits.max_decoded_bytes.saturating_sub(total_decoded_bytes);
        match type_code {
            1..=4 => {
                let obj_type = match type_code {
                    1 => ObjectType::Commit,
                    2 => ObjectType::Tree,
                    3 => ObjectType::Blob,
                    4 => ObjectType::Tag,
                    _ => unreachable!(),
                };
                if size > remaining_decoded {
                    return Err(GitError::InvalidPackFile(format!(
                        "thin pack decoded bytes ({}) exceed limit of {} bytes",
                        total_decoded_bytes.saturating_add(size),
                        limits.max_decoded_bytes
                    )));
                }
                let (data, consumed) = decompress_pack_zlib_entry(
                    &pack_bytes[pos..body_end],
                    size,
                    remaining_decoded,
                )?;
                pos += consumed;
                charge_decoded_bytes(
                    &mut total_decoded_bytes,
                    data.len(),
                    limits.max_decoded_bytes,
                )?;
                let oid = compute_object_hash(hash_kind, obj_type, &data)?;
                if !in_pack_oids.contains(&oid) {
                    in_pack_oids.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while recording thin-pack oid".into(),
                        )
                    })?;
                    in_pack_oids.insert(oid);
                }
                let obj_idx = if let Some(&existing_idx) = resolved_by_oid.get(&oid) {
                    existing_idx
                } else {
                    let idx = resolved_objects.len();
                    resolved_objects.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while storing thin-pack object".into(),
                        )
                    })?;
                    resolved_by_oid.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while indexing thin-pack oid".into(),
                        )
                    })?;
                    resolved_objects.push(ResolvedThinObject { obj_type, data });
                    resolved_by_oid.insert(oid, idx);
                    idx
                };
                if !resolved_by_offset.contains_key(&entry_offset) {
                    resolved_by_offset.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while indexing thin-pack offset".into(),
                        )
                    })?;
                }
                resolved_by_offset.insert(entry_offset, obj_idx);
            }
            6 => {
                // OFS_DELTA: negative offset varint.
                if pos >= body_end {
                    return Err(GitError::InvalidPackFile(
                        "truncated OFS_DELTA offset".into(),
                    ));
                }
                let mut ob = pack_bytes[pos];
                pos += 1;
                let mut neg_offset = (ob & 0x7f) as usize;
                while ob & 0x80 != 0 {
                    if pos >= body_end {
                        return Err(GitError::InvalidPackFile(
                            "truncated OFS_DELTA offset".into(),
                        ));
                    }
                    ob = pack_bytes[pos];
                    pos += 1;
                    neg_offset = neg_offset
                        .checked_add(1)
                        .and_then(|v| v.checked_shl(7))
                        .map(|v| v | (ob & 0x7f) as usize)
                        .ok_or_else(|| {
                            GitError::InvalidPackFile("OFS_DELTA offset overflow".into())
                        })?;
                }
                let base_offset = entry_offset.checked_sub(neg_offset).ok_or_else(|| {
                    GitError::InvalidPackFile(format!(
                        "invalid OFS_DELTA negative offset {neg_offset} at {entry_offset}"
                    ))
                })?;
                if size > remaining_decoded {
                    return Err(GitError::InvalidPackFile(format!(
                        "thin pack decoded bytes ({}) exceed limit of {} bytes",
                        total_decoded_bytes.saturating_add(size),
                        limits.max_decoded_bytes
                    )));
                }
                let (delta, consumed) = decompress_pack_zlib_entry(
                    &pack_bytes[pos..body_end],
                    size,
                    remaining_decoded,
                )?;
                pos += consumed;
                charge_decoded_bytes(
                    &mut total_decoded_bytes,
                    delta.len(),
                    limits.max_decoded_bytes,
                )?;
                pending.try_reserve(1).map_err(|_| {
                    GitError::InvalidPackFile(
                        "insufficient memory while queueing thin-pack OFS_DELTA".into(),
                    )
                })?;
                pending.push(PendingThinDelta {
                    entry_offset,
                    base: DeltaBaseSpec::Offset(base_offset),
                    delta,
                });
            }
            7 => {
                // REF_DELTA: raw base OID followed by zlib delta stream.
                let oid_end = pos
                    .checked_add(hash_len)
                    .ok_or_else(|| GitError::InvalidPackFile("REF_DELTA offset overflow".into()))?;
                if oid_end > body_end {
                    return Err(GitError::InvalidPackFile(
                        "truncated REF_DELTA base object id".into(),
                    ));
                }
                let base_oid = ObjectHash::from_bytes(&pack_bytes[pos..oid_end]).map_err(|e| {
                    GitError::InvalidPackFile(format!("invalid REF_DELTA base oid: {e}"))
                })?;
                pos = oid_end;
                if size > remaining_decoded {
                    return Err(GitError::InvalidPackFile(format!(
                        "thin pack decoded bytes ({}) exceed limit of {} bytes",
                        total_decoded_bytes.saturating_add(size),
                        limits.max_decoded_bytes
                    )));
                }
                let (delta, consumed) = decompress_pack_zlib_entry(
                    &pack_bytes[pos..body_end],
                    size,
                    remaining_decoded,
                )?;
                pos += consumed;
                charge_decoded_bytes(
                    &mut total_decoded_bytes,
                    delta.len(),
                    limits.max_decoded_bytes,
                )?;
                pending.try_reserve(1).map_err(|_| {
                    GitError::InvalidPackFile(
                        "insufficient memory while queueing thin-pack REF_DELTA".into(),
                    )
                })?;
                pending.push(PendingThinDelta {
                    entry_offset,
                    base: DeltaBaseSpec::Ref(base_oid),
                    delta,
                });
            }
            other => {
                return Err(GitError::InvalidPackFile(format!(
                    "invalid pack object type code {other}"
                )));
            }
        }
    }

    if pos != body_end {
        return Err(GitError::InvalidPackFile(format!(
            "unexpected trailing bytes in pack body ({pos} != {body_end})"
        )));
    }

    let mut external_bases: Vec<(ObjectHash, usize)> = Vec::new();
    let mut external_seen: HashSet<ObjectHash> = HashSet::new();

    while !pending.is_empty() {
        let mut next_pending = Vec::new();
        let mut progressed = false;

        for item in pending {
            let base_idx = match &item.base {
                DeltaBaseSpec::Offset(off) => resolved_by_offset.get(off).copied(),
                DeltaBaseSpec::Ref(oid) => resolved_by_oid.get(oid).copied(),
            };
            if let Some(base_idx) = base_idx {
                let remaining_decoded =
                    limits.max_decoded_bytes.saturating_sub(total_decoded_bytes);
                let (base_type, result) = {
                    let base_obj = &resolved_objects[base_idx];
                    let result =
                        apply_git_delta_with_limit(&base_obj.data, &item.delta, remaining_decoded)?;
                    (base_obj.obj_type, result)
                };
                charge_decoded_bytes(
                    &mut total_decoded_bytes,
                    result.len(),
                    limits.max_decoded_bytes,
                )?;
                let oid = compute_object_hash(hash_kind, base_type, &result)?;
                if !in_pack_oids.contains(&oid) {
                    in_pack_oids.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while recording resolved delta oid".into(),
                        )
                    })?;
                    in_pack_oids.insert(oid);
                }
                let obj_idx = if let Some(&existing_idx) = resolved_by_oid.get(&oid) {
                    existing_idx
                } else {
                    let idx = resolved_objects.len();
                    resolved_objects.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while storing resolved delta object".into(),
                        )
                    })?;
                    resolved_by_oid.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while indexing resolved delta oid".into(),
                        )
                    })?;
                    resolved_objects.push(ResolvedThinObject {
                        obj_type: base_type,
                        data: result,
                    });
                    resolved_by_oid.insert(oid, idx);
                    idx
                };
                if !resolved_by_offset.contains_key(&item.entry_offset) {
                    resolved_by_offset.try_reserve(1).map_err(|_| {
                        GitError::InvalidPackFile(
                            "insufficient memory while indexing resolved delta offset".into(),
                        )
                    })?;
                }
                resolved_by_offset.insert(item.entry_offset, obj_idx);
                progressed = true;
            } else {
                next_pending.try_reserve(1).map_err(|_| {
                    GitError::InvalidPackFile(
                        "insufficient memory while deferring pending thin-pack delta".into(),
                    )
                })?;
                next_pending.push(item);
            }
        }

        if progressed {
            pending = next_pending;
            continue;
        }

        // No in-pack delta progressed: pull unresolved REF_DELTA base(s) from local storage.
        // Note: `missing_refs` may include in-pack transitive delta targets that have not
        // yet been reconstructed because their own base has not been fetched yet. Defer
        // `ObjectNotFound` errors as long as at least one external base is fetched in this
        // pass so subsequent passes can reconstruct transitive deltas.
        let mut fetched_any = false;
        let mut first_missing_err: Option<GitError> = None;
        let mut missing_refs: Vec<ObjectHash> = Vec::new();
        for item in &next_pending {
            if let DeltaBaseSpec::Ref(oid) = &item.base
                && !resolved_by_oid.contains_key(oid)
            {
                missing_refs.try_reserve(1).map_err(|_| {
                    GitError::InvalidPackFile(
                        "insufficient memory while collecting missing delta bases".into(),
                    )
                })?;
                missing_refs.push(*oid);
            }
        }
        for base_oid in missing_refs {
            if resolved_by_oid.contains_key(&base_oid) {
                continue;
            }
            if total_objects >= limits.max_objects {
                return Err(GitError::InvalidPackFile(format!(
                    "thin pack object count exceeds limit of {} objects",
                    limits.max_objects
                )));
            }
            let remaining_decoded = limits.max_decoded_bytes.saturating_sub(total_decoded_bytes);
            let (base_type, base_data) = match load_base(&base_oid, remaining_decoded) {
                Ok(found) => found,
                Err(GitError::ObjectNotFound(detail)) => {
                    if first_missing_err.is_none() {
                        first_missing_err = Some(GitError::UnCompletedPackObject(format!(
                            "unresolved delta base {base_oid}: {detail}"
                        )));
                    }
                    continue;
                }
                Err(GitError::InvalidPackFile(msg)) => {
                    return Err(GitError::InvalidPackFile(msg));
                }
                Err(err) => {
                    return Err(GitError::UnCompletedPackObject(format!(
                        "unresolved delta base {base_oid}: {err}"
                    )));
                }
            };
            charge_decoded_bytes(
                &mut total_decoded_bytes,
                base_data.len(),
                limits.max_decoded_bytes,
            )?;
            let computed = compute_object_hash(hash_kind, base_type, &base_data)?;
            if computed != base_oid {
                return Err(GitError::InvalidPackFile(format!(
                    "external delta base integrity mismatch: expected {base_oid}, computed {computed}"
                )));
            }
            total_objects += 1;
            let idx = resolved_objects.len();
            resolved_objects.try_reserve(1).map_err(|_| {
                GitError::InvalidPackFile(
                    "insufficient memory while storing external delta base".into(),
                )
            })?;
            resolved_by_oid.try_reserve(1).map_err(|_| {
                GitError::InvalidPackFile(
                    "insufficient memory while indexing external delta base".into(),
                )
            })?;
            if !external_seen.contains(&base_oid) {
                external_seen.try_reserve(1).map_err(|_| {
                    GitError::InvalidPackFile(
                        "insufficient memory while tracking external delta base".into(),
                    )
                })?;
                external_bases.try_reserve(1).map_err(|_| {
                    GitError::InvalidPackFile(
                        "insufficient memory while recording external delta base".into(),
                    )
                })?;
                external_seen.insert(base_oid);
                external_bases.push((base_oid, idx));
            }
            resolved_objects.push(ResolvedThinObject {
                obj_type: base_type,
                data: base_data,
            });
            resolved_by_oid.insert(base_oid, idx);
            fetched_any = true;
        }

        if !fetched_any {
            if let Some(err) = first_missing_err {
                return Err(err);
            }
            return Err(GitError::UnCompletedPackObject(format!(
                "thin pack contains {} unresolvable delta object(s)",
                next_pending.len()
            )));
        }
        pending = next_pending;
    }

    // Never append an object that is already produced by an in-pack entry (e.g.
    // a transitive delta whose target already existed in local storage).
    external_bases.retain(|(oid, _)| !in_pack_oids.contains(oid));

    if external_bases.is_empty() {
        return Ok(None);
    }

    let appended_count = u32::try_from(external_bases.len())
        .map_err(|_| GitError::InvalidPackFile("completed pack object count exceeds u32".into()))?;
    let total_count = object_count
        .checked_add(appended_count)
        .ok_or_else(|| GitError::InvalidPackFile("completed pack object count overflow".into()))?;
    if (total_count as usize) > limits.max_objects {
        return Err(GitError::InvalidPackFile(format!(
            "completed thin pack object count {total_count} exceeds limit of {} objects",
            limits.max_objects
        )));
    }

    let mut completed = Vec::new();
    let estimated_cap = body_end
        .saturating_add(external_bases.len().saturating_mul(64))
        .saturating_add(hash_len);
    completed.try_reserve(estimated_cap).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory to assemble completed pack".into())
    })?;
    completed.extend_from_slice(&pack_bytes[..body_end]);
    completed[8..12].copy_from_slice(&total_count.to_be_bytes());
    for &(_oid, obj_idx) in &external_bases {
        let obj = &resolved_objects[obj_idx];
        completed.try_reserve(16).map_err(|_| {
            GitError::InvalidPackFile(
                "insufficient memory while writing external base header".into(),
            )
        })?;
        write_entry_header(
            &mut completed,
            pack_object_type_code(obj.obj_type),
            obj.data.len(),
        );
        compress_pack_zlib_entry_into(&obj.data, &mut completed)?;
    }
    let final_digest = ObjectHash::new_for_kind(hash_kind, &completed);
    let digest_bytes = final_digest.to_data();
    completed.try_reserve(digest_bytes.len()).map_err(|_| {
        GitError::InvalidPackFile("insufficient memory while writing pack checksum".into())
    })?;
    completed.extend_from_slice(&digest_bytes);

    Ok(Some(completed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference decoder FOR TESTS ONLY (the real arbiter is git itself in
    /// the push interop tests): replays a delta stream against a base.
    fn delta_apply(base: &[u8], delta: &[u8]) -> Vec<u8> {
        fn read_size(data: &[u8], cursor: &mut usize) -> usize {
            let mut size = 0usize;
            let mut shift = 0;
            loop {
                let byte = data[*cursor];
                *cursor += 1;
                size |= ((byte & 0x7f) as usize) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            size
        }
        let mut cursor = 0usize;
        let base_size = read_size(delta, &mut cursor);
        assert_eq!(base_size, base.len());
        let result_size = read_size(delta, &mut cursor);
        let mut out = Vec::with_capacity(result_size);
        while cursor < delta.len() {
            let instruction = delta[cursor];
            cursor += 1;
            if instruction & 0x80 != 0 {
                let mut offset = 0usize;
                for shift in 0..4 {
                    if instruction & (1 << shift) != 0 {
                        offset |= (delta[cursor] as usize) << (8 * shift);
                        cursor += 1;
                    }
                }
                let mut size = 0usize;
                for shift in 0..3 {
                    if instruction & (1 << (4 + shift)) != 0 {
                        size |= (delta[cursor] as usize) << (8 * shift);
                        cursor += 1;
                    }
                }
                if size == 0 {
                    size = 0x10000;
                }
                out.extend_from_slice(&base[offset..offset + size]);
            } else {
                let len = instruction as usize;
                out.extend_from_slice(&delta[cursor..cursor + len]);
                cursor += len;
            }
        }
        assert_eq!(out.len(), result_size);
        out
    }

    #[test]
    fn delta_roundtrips_typical_edits() {
        let base = b"The quick brown fox jumps over the lazy dog. ".repeat(100);
        // Small edit in the middle of a large blob.
        let mut new = base.clone();
        new.splice(1000..1010, b"EDITED-HERE".iter().copied());
        let delta = delta_encode(&base, &new);
        assert_eq!(delta_apply(&base, &delta), new);
        assert!(
            delta.len() < new.len() / 4,
            "large win on a small edit: {} vs {}",
            delta.len(),
            new.len()
        );
        // Append-only change.
        let mut appended = base.clone();
        appended.extend_from_slice(b"tail content");
        let delta = delta_encode(&base, &appended);
        assert_eq!(delta_apply(&base, &delta), appended);
        // Disjoint content (no matches) still round-trips as literals.
        let unrelated = b"completely different bytes".to_vec();
        let delta = delta_encode(&base, &unrelated);
        assert_eq!(delta_apply(&base, &delta), unrelated);
        // Empty edges.
        assert_eq!(delta_apply(b"", &delta_encode(b"", b"abc")), b"abc");
        assert_eq!(delta_apply(&base, &delta_encode(&base, b"")), b"");
    }

    #[test]
    fn copy_ops_split_at_64k_and_encode_the_exact_boundary() {
        // A 200 KiB identical prefix must split into 64 KiB copy ops
        // (including the zero-size-bytes encoding for exactly 0x10000).
        let base = vec![7u8; 200 * 1024];
        let mut new = base.clone();
        new.extend_from_slice(b"suffix");
        let delta = delta_encode(&base, &new);
        assert_eq!(delta_apply(&base, &delta), new);
    }

    fn encode_pack_for_kind(hash_kind: HashKind, entries: &[ThinPackEntry]) -> Vec<u8> {
        let mut pack = Vec::new();
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for entry in entries {
            match &entry.delta_base {
                None => {
                    write_entry_header(
                        &mut pack,
                        pack_object_type_code(entry.obj_type),
                        entry.data.len(),
                    );
                    pack.extend_from_slice(&zlib(&entry.data).expect("zlib entry"));
                }
                Some(base) => {
                    write_entry_header(&mut pack, 7, entry.data.len());
                    pack.extend_from_slice(&base.to_data());
                    pack.extend_from_slice(&zlib(&entry.data).expect("zlib delta"));
                }
            }
        }
        let digest = ObjectHash::new_for_kind(hash_kind, &pack);
        pack.extend_from_slice(&digest.to_data());
        pack
    }

    fn blob_oid(hash_kind: HashKind, data: &[u8]) -> ObjectHash {
        ObjectHash::from_type_and_data_for_kind(hash_kind, ObjectType::Blob, data)
            .expect("hash blob")
    }

    #[test]
    fn complete_thin_pack_resolves_external_and_transitive_deltas() {
        let kind = HashKind::Sha1;
        let base = b"base line for thin pack completion\n".repeat(16);
        let mut derived = base.clone();
        derived.extend_from_slice(b"first hop delta\n");
        let mut chained = derived.clone();
        chained.extend_from_slice(b"second hop delta\n");

        let base_oid = blob_oid(kind, &base);
        let derived_oid = blob_oid(kind, &derived);
        let chained_oid = blob_oid(kind, &chained);

        let pack = encode_pack_for_kind(
            kind,
            &[
                ThinPackEntry {
                    hash: derived_oid,
                    obj_type: ObjectType::Blob,
                    data: delta_encode(&base, &derived),
                    delta_base: Some(base_oid),
                },
                ThinPackEntry {
                    hash: chained_oid,
                    obj_type: ObjectType::Blob,
                    data: delta_encode(&derived, &chained),
                    delta_base: Some(derived_oid),
                },
            ],
        );

        let completed =
            complete_thin_pack_bytes_with_limits(&pack, kind, ThinPackLimits::default(), |oid| {
                if *oid == base_oid {
                    Ok((ObjectType::Blob, base.clone()))
                } else {
                    Err(GitError::ObjectNotFound(oid.to_string()))
                }
            })
            .expect("thin pack completion should succeed")
            .expect("external base should be appended");

        // Header object count increments from 2 -> 3.
        assert_eq!(
            u32::from_be_bytes([completed[8], completed[9], completed[10], completed[11]]),
            3
        );
        // Re-running completion on the completed pack returns Ok(None) (self-contained).
        let second = complete_thin_pack_bytes_with_limits(
            &completed,
            kind,
            ThinPackLimits::default(),
            |oid| Err(GitError::ObjectNotFound(oid.to_string())),
        )
        .expect("completed pack should validate");
        assert!(second.is_none(), "completed pack must be self-contained");
    }

    #[test]
    fn complete_thin_pack_enforces_input_size_limit() {
        let kind = HashKind::Sha1;
        let blob = b"some payload bytes for input cap test".to_vec();
        let oid = blob_oid(kind, &blob);
        let pack = encode_pack_for_kind(
            kind,
            &[ThinPackEntry {
                hash: oid,
                obj_type: ObjectType::Blob,
                data: blob,
                delta_base: None,
            }],
        );
        assert!(pack.len() > 32);

        let limits = ThinPackLimits {
            max_input_bytes: pack.len() - 1,
            ..ThinPackLimits::default()
        };
        let err = complete_thin_pack_bytes_with_limits(&pack, kind, limits, |oid| {
            Err(GitError::ObjectNotFound(oid.to_string()))
        })
        .expect_err("input larger than max_input_bytes must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_)) && err.to_string().contains("input size"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn complete_thin_pack_enforces_object_count_limit_including_u32_max_header() {
        let kind = HashKind::Sha1;

        // 1. Malicious header declaring u32::MAX objects must fail closed immediately
        //    without panicking on allocation.
        let mut hostile = Vec::new();
        hostile.extend_from_slice(b"PACK");
        hostile.extend_from_slice(&2u32.to_be_bytes());
        hostile.extend_from_slice(&u32::MAX.to_be_bytes());
        let trailer = ObjectHash::new_for_kind(kind, &hostile);
        hostile.extend_from_slice(&trailer.to_data());

        let err = complete_thin_pack_bytes_with_limits(
            &hostile,
            kind,
            ThinPackLimits::default(),
            |oid| Err(GitError::ObjectNotFound(oid.to_string())),
        )
        .expect_err("u32::MAX object count must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_)) && err.to_string().contains("object count"),
            "unexpected error: {err:?}"
        );

        // 2. In-pack entry count exceeding tight max_objects fails closed.
        let b1 = b"object one".to_vec();
        let b2 = b"object two".to_vec();
        let two_obj_pack = encode_pack_for_kind(
            kind,
            &[
                ThinPackEntry {
                    hash: blob_oid(kind, &b1),
                    obj_type: ObjectType::Blob,
                    data: b1,
                    delta_base: None,
                },
                ThinPackEntry {
                    hash: blob_oid(kind, &b2),
                    obj_type: ObjectType::Blob,
                    data: b2,
                    delta_base: None,
                },
            ],
        );
        let err = complete_thin_pack_bytes_with_limits(
            &two_obj_pack,
            kind,
            ThinPackLimits {
                max_objects: 1,
                ..ThinPackLimits::default()
            },
            |oid| Err(GitError::ObjectNotFound(oid.to_string())),
        )
        .expect_err("object count exceeding max_objects must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_)) && err.to_string().contains("object count"),
            "unexpected error: {err:?}"
        );

        // 3. Appending an external base that would exceed max_objects fails closed
        //    before invoking load_base.
        let base = b"external base blob".repeat(4);
        let mut derived = base.clone();
        derived.extend_from_slice(b"!");
        let base_oid = blob_oid(kind, &base);
        let derived_oid = blob_oid(kind, &derived);
        let thin_pack = encode_pack_for_kind(
            kind,
            &[ThinPackEntry {
                hash: derived_oid,
                obj_type: ObjectType::Blob,
                data: delta_encode(&base, &derived),
                delta_base: Some(base_oid),
            }],
        );
        let mut loader_called = false;
        let err = complete_thin_pack_bytes_with_limits(
            &thin_pack,
            kind,
            ThinPackLimits {
                max_objects: 1,
                ..ThinPackLimits::default()
            },
            |_| {
                loader_called = true;
                Ok((ObjectType::Blob, base.clone()))
            },
        )
        .expect_err("appended external base exceeding max_objects must fail closed");
        assert!(
            !loader_called,
            "load_base must not run once max_objects is reached"
        );
        assert!(
            matches!(err, GitError::InvalidPackFile(_)) && err.to_string().contains("object count"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn complete_thin_pack_enforces_aggregate_decoded_bytes_limit() {
        let kind = HashKind::Sha1;
        let base = b"0123456789abcdef".repeat(16); // 256 bytes
        let mut derived = base.clone();
        derived.extend_from_slice(b"tail"); // 260 bytes
        let base_oid = blob_oid(kind, &base);
        let derived_oid = blob_oid(kind, &derived);
        let delta = delta_encode(&base, &derived);

        // 1. Base object inflation exceeds aggregate decoded cap.
        let base_pack = encode_pack_for_kind(
            kind,
            &[ThinPackEntry {
                hash: base_oid,
                obj_type: ObjectType::Blob,
                data: base.clone(),
                delta_base: None,
            }],
        );
        let err = complete_thin_pack_bytes_with_limits(
            &base_pack,
            kind,
            ThinPackLimits {
                max_decoded_bytes: 100,
                ..ThinPackLimits::default()
            },
            |oid| Err(GitError::ObjectNotFound(oid.to_string())),
        )
        .expect_err("inflated base exceeding max_decoded_bytes must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_))
                && err.to_string().contains("decoded bytes"),
            "unexpected error: {err:?}"
        );

        // 2. Thin pack with delta + external base + resolved target:
        //    allow delta + external base, but fail closed when resolving target
        //    pushes aggregate decoded bytes over the budget.
        let thin_pack = encode_pack_for_kind(
            kind,
            &[ThinPackEntry {
                hash: derived_oid,
                obj_type: ObjectType::Blob,
                data: delta.clone(),
                delta_base: Some(base_oid),
            }],
        );
        // Tight cap that admits delta + external base, rejects reconstructed derived object.
        let cap_before_resolved = delta.len() + base.len() + 10;
        let err = complete_thin_pack_bytes_with_limits(
            &thin_pack,
            kind,
            ThinPackLimits {
                max_decoded_bytes: cap_before_resolved,
                ..ThinPackLimits::default()
            },
            |oid| {
                if *oid == base_oid {
                    Ok((ObjectType::Blob, base.clone()))
                } else {
                    Err(GitError::ObjectNotFound(oid.to_string()))
                }
            },
        )
        .expect_err("resolved delta exceeding remaining decoded budget must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_)),
            "unexpected error: {err:?}"
        );

        // Tight cap that admits delta, rejects external base itself.
        let cap_before_external = delta.len() + 10;
        let err = complete_thin_pack_bytes_with_limits(
            &thin_pack,
            kind,
            ThinPackLimits {
                max_decoded_bytes: cap_before_external,
                ..ThinPackLimits::default()
            },
            |oid| {
                if *oid == base_oid {
                    Ok((ObjectType::Blob, base.clone()))
                } else {
                    Err(GitError::ObjectNotFound(oid.to_string()))
                }
            },
        )
        .expect_err("external base exceeding remaining decoded budget must fail closed");
        assert!(
            matches!(err, GitError::InvalidPackFile(_))
                && err.to_string().contains("decoded bytes"),
            "unexpected error: {err:?}"
        );

        // Exact aggregate budget (delta + external base + resolved derived) succeeds!
        let exact_budget = delta.len() + base.len() + derived.len();
        let ok = complete_thin_pack_bytes_with_limits(
            &thin_pack,
            kind,
            ThinPackLimits {
                max_decoded_bytes: exact_budget,
                ..ThinPackLimits::default()
            },
            |oid| {
                if *oid == base_oid {
                    Ok((ObjectType::Blob, base.clone()))
                } else {
                    Err(GitError::ObjectNotFound(oid.to_string()))
                }
            },
        )
        .expect("exact decoded budget must succeed");
        assert!(ok.is_some(), "external base must be appended");
    }
}
