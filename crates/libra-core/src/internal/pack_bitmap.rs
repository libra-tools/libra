//! Git pack bitmap v1 (`.bitmap`) writer and parser with EWAH v2 bitmaps.
//!
//! Produces real, Git-compatible `pack-<checksum>.bitmap` files verifiable by
//! `git rev-list --use-bitmap-index --test-bitmap HEAD` for both SHA-1 and
//! SHA-256 repositories (`PLM-08` / `#674`).
//!
//! Format (`Documentation/technical/bitmap-format.txt`):
//! - Header:
//!   - 4-byte magic: `"BITM"`
//!   - 2-byte big-endian version: `1`
//!   - 2-byte big-endian flags: `0x0001` (`BITMAP_OPT_FULL_DAG`)
//!   - 4-byte big-endian `entry_count` (number of commit reachability bitmaps)
//!   - Pack checksum (`20` bytes for SHA-1, `32` bytes for SHA-256)
//! - 4 EWAH v2 type bitmaps (in pack offset order): commits, trees, blobs, tags
//! - `entry_count` commit entries:
//!   - 4-byte big-endian `commit_idx_pos` (index in the paired `.idx` sorted OID table)
//!   - 1-byte `xor_offset` (`0` = standalone, no XOR base)
//!   - 1-byte `flags` (`0`)
//!   - EWAH v2 reachability bitmap (in pack offset order)
//! - Trailing file checksum (`20` bytes for SHA-1, `32` bytes for SHA-256) over
//!   all preceding bytes.

#[cfg(not(windows))]
use std::io::Write;
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
};

use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::{
        object::{
            ObjectTrait,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
        pack::pack_index::{parse_idx_v1, parse_idx_v2},
    },
    utils::HashAlgorithm,
};

use crate::utils::client_storage::ClientStorage;

/// Pack bitmap v1 magic bytes (`"BITM"`).
pub const BITMAP_MAGIC: [u8; 4] = *b"BITM";
/// Pack bitmap format version 1.
pub const BITMAP_VERSION: u16 = 1;
/// Bitmap flag indicating every commit bitmap stores the full reachable DAG.
pub const BITMAP_OPT_FULL_DAG: u16 = 0x0001;

const RLW_RUNNING_LEN_BITS: u32 = 32;
const RLW_LITERAL_BITS: u32 = 31;
const RLW_RUNNING_LEN_MAX: u64 = (1u64 << RLW_RUNNING_LEN_BITS) - 1;
const RLW_LITERAL_MAX: u64 = (1u64 << RLW_LITERAL_BITS) - 1;

/// Maximum commits included unconditionally before stride sampling kicks in.
const UNCONDITIONAL_BITMAP_COMMITS: usize = 128;
/// Maximum uncompressed 64-bit words permitted when decoding a single EWAH bitmap
/// (16M words = 128 MiB = 1B+ packed objects), preventing memory-exhaustion attacks
/// from crafted `.bitmap` headers.
const MAX_EWAH_DECODED_WORDS: usize = 16 * 1024 * 1024;
/// Maximum cumulative decoded bytes permitted across all EWAH bitmaps (the 4 type
/// bitmaps plus all commit reachability bitmaps) in a single `.bitmap` file
/// (128 MiB), preventing small compressed `.bitmap` files from expanding into
/// gigabytes of decoded bitsets.
const MAX_TOTAL_BITMAP_DECODED_BYTES: usize = 128 * 1024 * 1024;
/// Minimum encoded size of a commit bitmap entry: 6-byte entry header
/// (`commit_idx_pos: u32`, `xor_offset: u8`, `flags: u8`) plus minimal 12-byte
/// EWAH envelope (`bit_size: u32`, `word_len: u32`, `rlw_pos: u32`).
const MIN_COMMIT_BITMAP_ENTRY_BYTES: usize = 18;

/// Dense bitset helper for building EWAH v2 bitmaps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EwahBitmap {
    words: Vec<u64>,
    bit_size: usize,
}

impl EwahBitmap {
    /// Create an empty bitmap.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty bitmap pre-allocated for `num_bits` bits.
    pub fn with_capacity(num_bits: usize) -> Self {
        let word_count = num_bits.div_ceil(64);
        Self {
            words: Vec::with_capacity(word_count),
            bit_size: 0,
        }
    }

    /// Set bit `bit` (`0`-indexed).
    pub fn set(&mut self, bit: usize) {
        let word_idx = bit / 64;
        if word_idx >= self.words.len() {
            self.words.resize(word_idx + 1, 0);
        }
        self.words[word_idx] |= 1u64 << (bit % 64);
        if bit + 1 > self.bit_size {
            self.bit_size = bit + 1;
        }
    }

    /// Return whether bit `bit` is set.
    pub fn get(&self, bit: usize) -> bool {
        let word_idx = bit / 64;
        self.words
            .get(word_idx)
            .is_some_and(|word| (word & (1u64 << (bit % 64))) != 0)
    }

    /// Bitwise OR `other` into `self`.
    pub fn union_with(&mut self, other: &Self) {
        if other.words.len() > self.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (dst, src) in self.words.iter_mut().zip(other.words.iter()) {
            *dst |= *src;
        }
        if other.bit_size > self.bit_size {
            self.bit_size = other.bit_size;
        }
    }

    /// Number of set bits.
    pub fn count_ones(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Logical bit length (`highest_set_bit + 1`, or `0` if empty).
    pub fn bit_size(&self) -> usize {
        self.bit_size
    }

    /// Iterate over all set bit positions in ascending order.
    pub fn iter_ones(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.count_ones());
        for (word_idx, &word) in self.words.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                out.push(word_idx * 64 + tz);
                w &= w - 1;
            }
        }
        out
    }

    /// Serialize to Git's EWAH v2 wire format (`ewah_serialize_to`):
    /// `bit_size: u32 BE`, `word_len: u32 BE`, `words: [u64 BE; word_len]`,
    /// `rlw_pos: u32 BE`.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        let bit_size_u32 = u32::try_from(self.bit_size).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("EWAH bitmap bit size {} exceeds u32::MAX", self.bit_size),
            )
        })?;

        let mut ewah_words: Vec<u64> = vec![0u64];
        let mut rlw_pos: usize = 0;
        let mut rlw_bit = false;
        let mut rlw_run_len: u64 = 0;
        let mut rlw_lit_len: u64 = 0;

        let active_words = self.bit_size.div_ceil(64);
        for &word in self.words.iter().take(active_words) {
            if word == 0 || word == u64::MAX {
                let clean_bit = word == u64::MAX;
                if rlw_lit_len == 0
                    && (rlw_run_len == 0 || rlw_bit == clean_bit)
                    && rlw_run_len < RLW_RUNNING_LEN_MAX
                {
                    if rlw_run_len == 0 {
                        rlw_bit = clean_bit;
                    }
                    rlw_run_len += 1;
                    ewah_words[rlw_pos] = pack_rlw(rlw_bit, rlw_run_len, 0);
                } else {
                    rlw_pos = ewah_words.len();
                    rlw_bit = clean_bit;
                    rlw_run_len = 1;
                    rlw_lit_len = 0;
                    ewah_words.push(pack_rlw(rlw_bit, rlw_run_len, 0));
                }
            } else {
                if rlw_lit_len == RLW_LITERAL_MAX {
                    rlw_pos = ewah_words.len();
                    rlw_bit = false;
                    rlw_run_len = 0;
                    rlw_lit_len = 0;
                    ewah_words.push(0);
                }
                rlw_lit_len += 1;
                ewah_words[rlw_pos] = pack_rlw(rlw_bit, rlw_run_len, rlw_lit_len);
                ewah_words.push(word);
            }
        }

        let word_len_u32 = u32::try_from(ewah_words.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "EWAH bitmap word count exceeds u32::MAX",
            )
        })?;
        let rlw_pos_u32 = u32::try_from(rlw_pos).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "EWAH bitmap RLW offset exceeds u32::MAX",
            )
        })?;

        let mut out = Vec::with_capacity(12 + ewah_words.len() * 8);
        out.extend_from_slice(&bit_size_u32.to_be_bytes());
        out.extend_from_slice(&word_len_u32.to_be_bytes());
        for word in ewah_words {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&rlw_pos_u32.to_be_bytes());
        Ok(out)
    }

    /// Decode an EWAH v2 bitmap from `bytes`, returning `(bitmap, bytes_consumed)`.
    pub fn decode(bytes: &[u8]) -> io::Result<(Self, usize)> {
        let mut decoded_bytes_used = 0usize;
        Self::decode_with_budget(
            bytes,
            &mut decoded_bytes_used,
            MAX_TOTAL_BITMAP_DECODED_BYTES,
        )
    }

    /// Decode an EWAH v2 bitmap from `bytes` while enforcing a cumulative decoded-byte
    /// budget shared across multiple bitmaps, checking the budget before reserving any
    /// decoded storage.
    fn decode_with_budget(
        bytes: &[u8],
        decoded_bytes_used: &mut usize,
        max_total_decoded_bytes: usize,
    ) -> io::Result<(Self, usize)> {
        if bytes.len() < 12 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated EWAH bitmap header",
            ));
        }
        let bit_size = read_u32_be(bytes, 0)? as usize;
        let valid_words = bit_size.div_ceil(64);
        if valid_words > MAX_EWAH_DECODED_WORDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "EWAH bitmap decoded word count {valid_words} exceeds maximum ({MAX_EWAH_DECODED_WORDS})"
                ),
            ));
        }
        let decoded_bytes = valid_words
            .checked_mul(std::mem::size_of::<u64>())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "EWAH bitmap decoded byte size overflow",
                )
            })?;
        let next_total_decoded_bytes =
            decoded_bytes_used
                .checked_add(decoded_bytes)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "pack bitmap aggregate decoded byte count overflow",
                    )
                })?;
        if next_total_decoded_bytes > max_total_decoded_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "pack bitmap aggregate decoded size ({next_total_decoded_bytes} bytes) exceeds maximum limit ({max_total_decoded_bytes} bytes)"
                ),
            ));
        }
        let word_len = read_u32_be(bytes, 4)? as usize;
        let words_bytes = word_len.checked_mul(8).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "EWAH word length overflow")
        })?;
        let total_len = 8usize
            .checked_add(words_bytes)
            .and_then(|v| v.checked_add(4))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "EWAH total length overflow")
            })?;
        if bytes.len() < total_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated EWAH bitmap payload",
            ));
        }

        let mut compressed = Vec::new();
        compressed.try_reserve_exact(word_len).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to allocate EWAH compressed buffer ({word_len} words): {err}"),
            )
        })?;
        for i in 0..word_len {
            compressed.push(read_u64_be(bytes, 8 + i * 8)?);
        }
        let rlw_pos = read_u32_be(bytes, 8 + words_bytes)? as usize;
        if word_len > 0 && rlw_pos >= word_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("EWAH RLW position {rlw_pos} out of bounds for {word_len} words"),
            ));
        }

        let mut raw_words: Vec<u64> = Vec::new();
        raw_words.try_reserve_exact(valid_words).map_err(|err| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!("failed to allocate {valid_words} decoded EWAH words: {err}"),
            )
        })?;
        let mut cursor = 0usize;
        while cursor < compressed.len() {
            let rlw = compressed[cursor];
            cursor += 1;
            let running_bit = (rlw & 1) != 0;
            let running_len = ((rlw >> 1) & RLW_RUNNING_LEN_MAX) as usize;
            let literal_words = ((rlw >> 33) & RLW_LITERAL_MAX) as usize;

            let Some(next_after_run) = raw_words.len().checked_add(running_len) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "EWAH running length overflow",
                ));
            };
            if next_after_run > valid_words {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "EWAH running length extends decoded words to {next_after_run}, exceeding bit_size ({bit_size})"
                    ),
                ));
            }
            if running_len > 0 {
                let fill_word = if running_bit { u64::MAX } else { 0u64 };
                raw_words.resize(next_after_run, fill_word);
            }

            let Some(lit_end) = cursor.checked_add(literal_words) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "EWAH literal word cursor overflow",
                ));
            };
            if lit_end > compressed.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "EWAH literal word count exceeds buffer",
                ));
            }
            let Some(next_after_lit) = raw_words.len().checked_add(literal_words) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "EWAH literal word count overflow",
                ));
            };
            if next_after_lit > valid_words {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "EWAH literal words extend decoded words to {next_after_lit}, exceeding bit_size ({bit_size})"
                    ),
                ));
            }
            if literal_words > 0 {
                raw_words.extend_from_slice(&compressed[cursor..lit_end]);
            }
            cursor = lit_end;
        }

        // Mask any stray bits beyond `bit_size` in the final word if present.
        if !bit_size.is_multiple_of(64)
            && raw_words.len() == valid_words
            && let Some(last) = raw_words.last_mut()
        {
            let rem = bit_size % 64;
            *last &= (1u64 << rem) - 1;
        }

        *decoded_bytes_used = next_total_decoded_bytes;
        Ok((
            Self {
                words: raw_words,
                bit_size,
            },
            total_len,
        ))
    }
}

fn pack_rlw(running_bit: bool, running_len: u64, literal_words: u64) -> u64 {
    u64::from(running_bit)
        | ((running_len & RLW_RUNNING_LEN_MAX) << 1)
        | ((literal_words & RLW_LITERAL_MAX) << 33)
}

fn read_u16_be(bytes: &[u8], offset: usize) -> io::Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u16"))?;
    let arr: [u8; 2] = slice
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid u16 slice"))?;
    Ok(u16::from_be_bytes(arr))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> io::Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u32"))?;
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid u32 slice"))?;
    Ok(u32::from_be_bytes(arr))
}

fn read_u64_be(bytes: &[u8], offset: usize) -> io::Result<u64> {
    let slice = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated u64"))?;
    let arr: [u8; 8] = slice
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid u64 slice"))?;
    Ok(u64::from_be_bytes(arr))
}

/// Parsed commit entry inside a `.bitmap` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommitBitmap {
    /// Index of the commit OID in the paired `.idx` sorted OID table.
    pub commit_idx_pos: u32,
    pub xor_offset: u8,
    pub flags: u8,
    pub bitmap: EwahBitmap,
}

/// Parsed representation of a Git pack bitmap v1 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPackBitmap {
    pub version: u16,
    pub flags: u16,
    pub pack_checksum: Vec<u8>,
    pub commits_type: EwahBitmap,
    pub trees_type: EwahBitmap,
    pub blobs_type: EwahBitmap,
    pub tags_type: EwahBitmap,
    pub commit_bitmaps: Vec<ParsedCommitBitmap>,
    pub file_checksum: Vec<u8>,
}

/// Parse and verify a Git pack bitmap v1 byte buffer (including trailing hash).
pub fn parse_pack_bitmap(bytes: &[u8], hash_kind: HashKind) -> io::Result<ParsedPackBitmap> {
    parse_pack_bitmap_with_budget(bytes, hash_kind, MAX_TOTAL_BITMAP_DECODED_BYTES)
}

fn parse_pack_bitmap_with_budget(
    bytes: &[u8],
    hash_kind: HashKind,
    max_total_decoded_bytes: usize,
) -> io::Result<ParsedPackBitmap> {
    let hash_len = hash_kind.size();
    let header_len = 12 + hash_len;
    if bytes.len() < header_len + hash_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bitmap file shorter than header and checksum",
        ));
    }
    if &bytes[0..4] != BITMAP_MAGIC.as_slice() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid bitmap magic (expected BITM)",
        ));
    }
    let version = read_u16_be(bytes, 4)?;
    if version != BITMAP_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported bitmap version {version}"),
        ));
    }
    let flags = read_u16_be(bytes, 6)?;
    let entry_count = read_u32_be(bytes, 8)? as usize;
    let pack_checksum = bytes[12..12 + hash_len].to_vec();

    // Verify trailing file checksum over all preceding bytes.
    let payload_end = bytes.len() - hash_len;
    let file_checksum = bytes[payload_end..].to_vec();
    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&bytes[..payload_end]);
    let computed = hasher.finalize_object_hash();
    if computed.as_ref() != file_checksum.as_slice() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bitmap trailing file checksum mismatch",
        ));
    }

    let mut pos = header_len;
    let mut decoded_bytes_used = 0usize;
    let (commits_type, consumed) = EwahBitmap::decode_with_budget(
        &bytes[pos..payload_end],
        &mut decoded_bytes_used,
        max_total_decoded_bytes,
    )?;
    pos += consumed;
    let (trees_type, consumed) = EwahBitmap::decode_with_budget(
        &bytes[pos..payload_end],
        &mut decoded_bytes_used,
        max_total_decoded_bytes,
    )?;
    pos += consumed;
    let (blobs_type, consumed) = EwahBitmap::decode_with_budget(
        &bytes[pos..payload_end],
        &mut decoded_bytes_used,
        max_total_decoded_bytes,
    )?;
    pos += consumed;
    let (tags_type, consumed) = EwahBitmap::decode_with_budget(
        &bytes[pos..payload_end],
        &mut decoded_bytes_used,
        max_total_decoded_bytes,
    )?;
    pos += consumed;

    let max_entries = payload_end.saturating_sub(pos) / MIN_COMMIT_BITMAP_ENTRY_BYTES;
    if entry_count > max_entries {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "bitmap entry count {entry_count} exceeds maximum possible entries ({max_entries}) for remaining payload"
            ),
        ));
    }

    let mut commit_bitmaps = Vec::new();
    commit_bitmaps
        .try_reserve_exact(entry_count)
        .map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to allocate {entry_count} commit bitmap entries: {err}"),
            )
        })?;
    for _ in 0..entry_count {
        if pos + 6 > payload_end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated commit bitmap entry header",
            ));
        }
        let commit_idx_pos = read_u32_be(bytes, pos)?;
        let xor_offset = bytes[pos + 4];
        let entry_flags = bytes[pos + 5];
        pos += 6;
        let (bitmap, consumed) = EwahBitmap::decode_with_budget(
            &bytes[pos..payload_end],
            &mut decoded_bytes_used,
            max_total_decoded_bytes,
        )?;
        pos += consumed;
        commit_bitmaps.push(ParsedCommitBitmap {
            commit_idx_pos,
            xor_offset,
            flags: entry_flags,
            bitmap,
        });
    }

    Ok(ParsedPackBitmap {
        version,
        flags,
        pack_checksum,
        commits_type,
        trees_type,
        blobs_type,
        tags_type,
        commit_bitmaps,
        file_checksum,
    })
}

/// Metadata returned after publishing a `.bitmap` file.
#[derive(Debug, Clone)]
pub struct BitmapPublication {
    pub path: PathBuf,
    pub commit_bitmap_count: usize,
    pub durable: bool,
}

/// Generate and durably write `pack-<checksum>.bitmap` for the given `.pack`
/// and `.idx` files.
pub fn write_pack_bitmap(
    storage: &ClientStorage,
    pack_path: &Path,
    idx_path: &Path,
    ref_tips: &[ObjectHash],
    hash_kind: HashKind,
) -> io::Result<BitmapPublication> {
    let idx_bytes = fs::read(idx_path)?;
    let (idx_entries, pack_checksum) = parse_idx_entries_and_checksum(&idx_bytes, hash_kind)?;

    // Build idx_pos (OID-sorted) and pack_pos (pack-offset-sorted) tables.
    let object_count = idx_entries.len();
    let mut oid_to_idx_pos: HashMap<ObjectHash, u32> = HashMap::with_capacity(object_count);
    let mut by_offset: Vec<(u64, ObjectHash)> = Vec::with_capacity(object_count);
    for (idx_pos, (oid, offset)) in idx_entries.iter().enumerate() {
        let idx_u32 = u32::try_from(idx_pos).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "pack object count exceeds u32::MAX",
            )
        })?;
        oid_to_idx_pos.insert(*oid, idx_u32);
        by_offset.push((*offset, *oid));
    }
    by_offset.sort_by_key(|(offset, _)| *offset);

    let mut oid_to_pack_pos: HashMap<ObjectHash, usize> = HashMap::with_capacity(object_count);
    let mut commits_type = EwahBitmap::with_capacity(object_count);
    let mut trees_type = EwahBitmap::with_capacity(object_count);
    let mut blobs_type = EwahBitmap::with_capacity(object_count);
    let mut tags_type = EwahBitmap::with_capacity(object_count);
    let mut packed_commits: Vec<ObjectHash> = Vec::new();

    for (pack_pos, (_, oid)) in by_offset.iter().enumerate() {
        oid_to_pack_pos.insert(*oid, pack_pos);
        let obj_type = storage.get_object_type(oid).map_err(|err| {
            io::Error::other(format!("failed to read object type for {oid}: {err}"))
        })?;
        match obj_type {
            ObjectType::Commit => {
                commits_type.set(pack_pos);
                packed_commits.push(*oid);
            }
            ObjectType::Tree => trees_type.set(pack_pos),
            ObjectType::Blob => blobs_type.set(pack_pos),
            ObjectType::Tag => tags_type.set(pack_pos),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected object type {other:?} for packed object {oid}"),
                ));
            }
        }
    }

    // Parse commit graph (tree_id, parents, committer timestamp) for packed commits.
    let mut commit_info: HashMap<ObjectHash, (ObjectHash, Vec<ObjectHash>, i64)> =
        HashMap::with_capacity(packed_commits.len());
    for &commit_oid in &packed_commits {
        let data = storage.get(&commit_oid).map_err(|err| {
            io::Error::other(format!("failed to read commit {commit_oid}: {err}"))
        })?;
        let commit = Commit::from_bytes(&data, commit_oid).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to decode commit {commit_oid}: {err}"),
            )
        })?;
        commit_info.insert(
            commit_oid,
            (
                commit.tree_id,
                commit.parent_commit_ids,
                commit.committer.timestamp as i64,
            ),
        );
    }

    // Peel ref tips (following annotated tag chains) to packed commits.
    let mut tip_commits: HashSet<ObjectHash> = HashSet::new();
    for &tip in ref_tips {
        let mut current = tip;
        for _ in 0..32 {
            if commit_info.contains_key(&current) {
                tip_commits.insert(current);
                break;
            }
            match storage.get_object_type(&current) {
                Ok(ObjectType::Tag) => {
                    let Ok(raw) = storage.get(&current) else {
                        break;
                    };
                    let Ok(tag_obj) =
                        git_internal::internal::object::tag::Tag::from_bytes(&raw, current)
                    else {
                        break;
                    };
                    current = tag_obj.object_hash;
                }
                _ => break,
            }
        }
    }

    // Select commits to receive reachability bitmaps.
    let selected_commits = select_bitmap_commits(&packed_commits, &tip_commits, &commit_info);

    // Order all commits needed by `selected_commits` topologically (parents first)
    // so each commit bitmap is computed once by unioning parent bitmaps + tree closure.
    let topo_order = topological_commit_order(&selected_commits, &commit_info);
    let mut tree_cache: HashMap<ObjectHash, EwahBitmap> = HashMap::new();
    let mut commit_bitmaps_map: HashMap<ObjectHash, EwahBitmap> =
        HashMap::with_capacity(topo_order.len());

    for commit_oid in topo_order {
        let mut bm = EwahBitmap::with_capacity(object_count);
        if let Some(&pack_pos) = oid_to_pack_pos.get(&commit_oid) {
            bm.set(pack_pos);
        }
        if let Some((tree_oid, parents, _)) = commit_info.get(&commit_oid) {
            let tree_bm = compute_tree_bitmap(
                storage,
                *tree_oid,
                &oid_to_pack_pos,
                &mut tree_cache,
                object_count,
            )?;
            bm.union_with(&tree_bm);
            for parent_oid in parents {
                if let Some(parent_bm) = commit_bitmaps_map.get(parent_oid) {
                    bm.union_with(parent_bm);
                }
            }
        }
        commit_bitmaps_map.insert(commit_oid, bm);
    }

    // Assemble selected commit entries sorted deterministically by `.idx` position.
    let mut commit_entries: Vec<(u32, ObjectHash)> = selected_commits
        .into_iter()
        .filter_map(|oid| oid_to_idx_pos.get(&oid).copied().map(|pos| (pos, oid)))
        .collect();
    commit_entries.sort_by_key(|(idx_pos, _)| *idx_pos);

    let entry_count_u32 = u32::try_from(commit_entries.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "bitmap entry count exceeds u32::MAX",
        )
    })?;

    // Serialize BITM v1 payload.
    let mut out = Vec::new();
    out.extend_from_slice(&BITMAP_MAGIC);
    out.extend_from_slice(&BITMAP_VERSION.to_be_bytes());
    out.extend_from_slice(&BITMAP_OPT_FULL_DAG.to_be_bytes());
    out.extend_from_slice(&entry_count_u32.to_be_bytes());
    out.extend_from_slice(&pack_checksum);

    out.extend_from_slice(&commits_type.encode()?);
    out.extend_from_slice(&trees_type.encode()?);
    out.extend_from_slice(&blobs_type.encode()?);
    out.extend_from_slice(&tags_type.encode()?);

    for (commit_idx_pos, commit_oid) in &commit_entries {
        let bm = commit_bitmaps_map.get(commit_oid).ok_or_else(|| {
            io::Error::other(format!("missing computed bitmap for commit {commit_oid}"))
        })?;
        out.extend_from_slice(&commit_idx_pos.to_be_bytes());
        out.push(0u8); // xor_offset = 0 (no XOR base)
        out.push(0u8); // flags = 0
        out.extend_from_slice(&bm.encode()?);
    }

    let mut hasher = HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&out);
    let file_checksum = hasher.finalize_object_hash();
    out.extend_from_slice(file_checksum.as_ref());

    let bitmap_path = pack_path.with_extension("bitmap");
    let durable = write_sidecar_atomic(&bitmap_path, &out)?;

    Ok(BitmapPublication {
        path: bitmap_path,
        commit_bitmap_count: commit_entries.len(),
        durable,
    })
}

fn select_bitmap_commits(
    packed_commits: &[ObjectHash],
    tip_commits: &HashSet<ObjectHash>,
    commit_info: &HashMap<ObjectHash, (ObjectHash, Vec<ObjectHash>, i64)>,
) -> Vec<ObjectHash> {
    if packed_commits.len() <= UNCONDITIONAL_BITMAP_COMMITS {
        return packed_commits.to_vec();
    }

    let mut ordered: Vec<(i64, ObjectHash)> = packed_commits
        .iter()
        .map(|oid| {
            let ts = commit_info.get(oid).map(|(_, _, ts)| *ts).unwrap_or(0);
            (ts, *oid)
        })
        .collect();
    // Newest commits first, deterministic tie-breaker on OID bytes.
    ordered.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.as_ref().cmp(b.1.as_ref())));

    let mut selected: BTreeSet<ObjectHash> = BTreeSet::new();
    for &tip in tip_commits {
        selected.insert(tip);
    }
    for (idx, (_, oid)) in ordered.into_iter().enumerate() {
        if idx < UNCONDITIONAL_BITMAP_COMMITS || idx % 100 == 0 {
            selected.insert(oid);
        }
    }
    selected.into_iter().collect()
}

fn topological_commit_order(
    roots: &[ObjectHash],
    commit_info: &HashMap<ObjectHash, (ObjectHash, Vec<ObjectHash>, i64)>,
) -> Vec<ObjectHash> {
    // Collect subgraph of packed commits reachable from `roots`.
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();
    for &root in roots {
        if commit_info.contains_key(&root) && visited.insert(root) {
            queue.push_back(root);
        }
    }
    while let Some(oid) = queue.pop_front() {
        if let Some((_, parents, _)) = commit_info.get(&oid) {
            for &parent in parents {
                if commit_info.contains_key(&parent) && visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
    }

    // Kahn's algorithm: edges go parent -> child so parents come out first.
    let mut in_degree: HashMap<ObjectHash, usize> = HashMap::with_capacity(visited.len());
    let mut children: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::with_capacity(visited.len());
    for &oid in &visited {
        in_degree.entry(oid).or_insert(0);
        if let Some((_, parents, _)) = commit_info.get(&oid) {
            let mut count = 0usize;
            for &parent in parents {
                if visited.contains(&parent) {
                    children.entry(parent).or_default().push(oid);
                    count += 1;
                }
            }
            in_degree.insert(oid, count);
        }
    }

    let mut ready: VecDeque<ObjectHash> = in_degree
        .iter()
        .filter_map(|(&oid, &deg)| (deg == 0).then_some(oid))
        .collect();
    let mut order = Vec::with_capacity(visited.len());
    while let Some(oid) = ready.pop_front() {
        order.push(oid);
        if let Some(kids) = children.get(&oid) {
            for &kid in kids {
                if let Some(deg) = in_degree.get_mut(&kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push_back(kid);
                    }
                }
            }
        }
    }

    // If a malformed cycle left any nodes unvisited, append them safely.
    if order.len() < visited.len() {
        let emitted: HashSet<ObjectHash> = order.iter().copied().collect();
        for oid in visited {
            if !emitted.contains(&oid) {
                order.push(oid);
            }
        }
    }
    order
}

fn compute_tree_bitmap(
    storage: &ClientStorage,
    root_tree_oid: ObjectHash,
    oid_to_pack_pos: &HashMap<ObjectHash, usize>,
    cache: &mut HashMap<ObjectHash, EwahBitmap>,
    object_count: usize,
) -> io::Result<EwahBitmap> {
    if let Some(cached) = cache.get(&root_tree_oid) {
        return Ok(cached.clone());
    }

    // Iterative post-order traversal to avoid deep recursion on nested trees.
    let mut stack: Vec<(ObjectHash, bool)> = vec![(root_tree_oid, false)];
    let mut in_progress: HashSet<ObjectHash> = HashSet::new();

    while let Some((tree_oid, expanded)) = stack.pop() {
        if cache.contains_key(&tree_oid) {
            continue;
        }
        if !expanded {
            if !in_progress.insert(tree_oid) {
                // Guard against malformed tree cycles.
                continue;
            }
            stack.push((tree_oid, true));
            let Some(_) = oid_to_pack_pos.get(&tree_oid) else {
                continue;
            };
            let data = storage.get(&tree_oid).map_err(|err| {
                io::Error::other(format!("failed to read tree {tree_oid}: {err}"))
            })?;
            let tree = Tree::from_bytes(&data, tree_oid).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to decode tree {tree_oid}: {err}"),
                )
            })?;
            for item in tree.tree_items {
                if item.mode == TreeItemMode::Tree && !cache.contains_key(&item.id) {
                    stack.push((item.id, false));
                }
            }
        } else {
            in_progress.remove(&tree_oid);
            let mut bm = EwahBitmap::with_capacity(object_count);
            if let Some(&pack_pos) = oid_to_pack_pos.get(&tree_oid) {
                bm.set(pack_pos);
                let data = storage.get(&tree_oid).map_err(|err| {
                    io::Error::other(format!("failed to read tree {tree_oid}: {err}"))
                })?;
                let tree = Tree::from_bytes(&data, tree_oid).map_err(|err| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("failed to decode tree {tree_oid}: {err}"),
                    )
                })?;
                for item in tree.tree_items {
                    match item.mode {
                        TreeItemMode::Commit => {
                            // Gitlinks (submodules) are not objects in this pack.
                        }
                        TreeItemMode::Tree => {
                            if let Some(sub_bm) = cache.get(&item.id) {
                                bm.union_with(sub_bm);
                            } else if let Some(&sub_pos) = oid_to_pack_pos.get(&item.id) {
                                bm.set(sub_pos);
                            }
                        }
                        _ => {
                            if let Some(&blob_pos) = oid_to_pack_pos.get(&item.id) {
                                bm.set(blob_pos);
                            }
                        }
                    }
                }
            }
            cache.insert(tree_oid, bm);
        }
    }

    Ok(cache.get(&root_tree_oid).cloned().unwrap_or_default())
}

type IdxObjectOffsets = Vec<(ObjectHash, u64)>;

fn parse_idx_entries_and_checksum(
    idx_bytes: &[u8],
    hash_kind: HashKind,
) -> io::Result<(IdxObjectOffsets, Vec<u8>)> {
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
        parse_idx_v2(idx_bytes, hash_kind)
            .map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, format!("parse idx v2: {err}"))
            })?
            .entries
            .into_iter()
            .map(|e| (e.hash, e.offset))
            .collect()
    } else if hash_kind == HashKind::Sha1 {
        parse_idx_v1(idx_bytes)
            .map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, format!("parse idx v1: {err}"))
            })?
            .entries
            .into_iter()
            .map(|e| (e.hash, e.offset))
            .collect()
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pack index v1 is unsupported for SHA-256 repositories",
        ));
    };

    Ok((entries, pack_checksum))
}

#[cfg(windows)]
pub(crate) fn write_sidecar_atomic(target_path: &Path, bytes: &[u8]) -> io::Result<bool> {
    // `write_atomic` flushes the staged file through its writable handle and
    // publishes with MoveFileExW(MOVEFILE_WRITE_THROUGH); avoid reopening the
    // final (possibly read-only) pack sidecar with a read-only handle to fsync.
    crate::utils::atomic_write::write_atomic(target_path, bytes, true)?;
    Ok(true)
}

#[cfg(not(windows))]
pub(crate) fn write_sidecar_atomic(target_path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let parent = target_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "sidecar path '{}' has no parent directory",
                target_path.display()
            ),
        )
    })?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::tempdir_in(parent)?;
    let staged_file = staging.path().join("sidecar.tmp");
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_file)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&staged_file, target_path)?;
    fs::File::open(target_path)?.sync_all()?;
    fsync_dir_best_effort(parent)
}

#[cfg(not(windows))]
fn fsync_dir_best_effort(dir: &Path) -> io::Result<bool> {
    match fs::File::open(dir) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewah_empty_roundtrips() {
        let bm = EwahBitmap::new();
        let encoded = bm.encode().expect("encode empty");
        // bit_size=0, word_len=1, words=[0], rlw_pos=0 => 12 + 8 = 20 bytes
        assert_eq!(encoded.len(), 20);
        let (decoded, consumed) = EwahBitmap::decode(&encoded).expect("decode empty");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.bit_size(), 0);
        assert_eq!(decoded.count_ones(), 0);
    }

    #[test]
    fn ewah_sparse_and_dense_runs_roundtrip() {
        let mut bm = EwahBitmap::new();
        // Clean 1s run in word 1 (bits 64..128) and word 2 (bits 128..192)
        for b in 64..192 {
            bm.set(b);
        }
        // Clean 0s run in words 3..5, then literal in word 5
        bm.set(320);
        bm.set(325);
        bm.set(383);
        // Leading literal bit in word 0
        bm.set(0);
        bm.set(7);

        let encoded = bm.encode().expect("encode mixed");
        let (decoded, consumed) = EwahBitmap::decode(&encoded).expect("decode mixed");
        assert_eq!(consumed, encoded.len());
        assert_eq!(decoded.bit_size(), 384);
        assert_eq!(decoded.iter_ones(), bm.iter_ones());
    }

    #[test]
    fn ewah_union_combines_disjoint_and_overlapping_bits() {
        let mut a = EwahBitmap::new();
        a.set(1);
        a.set(70);
        let mut b = EwahBitmap::new();
        b.set(70);
        b.set(200);
        a.union_with(&b);
        assert_eq!(a.iter_ones(), vec![1, 70, 200]);
        assert_eq!(a.bit_size(), 201);
    }

    #[test]
    fn parse_pack_bitmap_rejects_corrupted_checksum() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&BITMAP_MAGIC);
        bytes.extend_from_slice(&BITMAP_VERSION.to_be_bytes());
        bytes.extend_from_slice(&BITMAP_OPT_FULL_DAG.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&[0x11u8; 20]); // pack checksum
        let empty = EwahBitmap::new().encode().expect("encode");
        for _ in 0..4 {
            bytes.extend_from_slice(&empty);
        }
        let mut hasher = HashAlgorithm::new_for_kind(HashKind::Sha1);
        hasher.update(&bytes);
        bytes.extend_from_slice(hasher.finalize_object_hash().as_ref());

        let parsed = parse_pack_bitmap(&bytes, HashKind::Sha1).expect("valid bitmap parses");
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.flags, BITMAP_OPT_FULL_DAG);
        assert!(parsed.commit_bitmaps.is_empty());

        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(parse_pack_bitmap(&bytes, HashKind::Sha1).is_err());
    }

    #[test]
    fn ewah_decode_rejects_huge_running_len_and_excessive_bit_size() {
        // 1. Small bit_size (64 -> 1 word) with crafted RLW running_len = 0x7FFF_FFFF.
        let mut crafted = Vec::new();
        crafted.extend_from_slice(&64u32.to_be_bytes());
        crafted.extend_from_slice(&1u32.to_be_bytes());
        crafted.extend_from_slice(&pack_rlw(true, 0x7FFF_FFFF, 0).to_be_bytes());
        crafted.extend_from_slice(&0u32.to_be_bytes());
        let err = EwahBitmap::decode(&crafted).expect_err("huge running_len must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // 2. Huge bit_size exceeding MAX_EWAH_DECODED_WORDS * 64 rejected before allocating.
        let mut huge_bits = Vec::new();
        huge_bits.extend_from_slice(&u32::MAX.to_be_bytes());
        huge_bits.extend_from_slice(&1u32.to_be_bytes());
        huge_bits.extend_from_slice(&0u64.to_be_bytes());
        huge_bits.extend_from_slice(&0u32.to_be_bytes());
        let err = EwahBitmap::decode(&huge_bits).expect_err("huge bit_size must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn parse_pack_bitmap_rejects_inflated_entry_count_before_allocation() {
        for bogus_count in [1_000_000u32, u32::MAX] {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&BITMAP_MAGIC);
            bytes.extend_from_slice(&BITMAP_VERSION.to_be_bytes());
            bytes.extend_from_slice(&BITMAP_OPT_FULL_DAG.to_be_bytes());
            bytes.extend_from_slice(&bogus_count.to_be_bytes());
            bytes.extend_from_slice(&[0x22u8; 20]); // pack checksum
            let empty = EwahBitmap::new().encode().expect("encode empty");
            for _ in 0..4 {
                bytes.extend_from_slice(&empty);
            }
            let mut hasher = HashAlgorithm::new_for_kind(HashKind::Sha1);
            hasher.update(&bytes);
            bytes.extend_from_slice(hasher.finalize_object_hash().as_ref());

            let err = parse_pack_bitmap(&bytes, HashKind::Sha1)
                .expect_err("inflated entry_count must fail closed");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    fn encode_clean_ones_ewah(word_count: u32) -> Vec<u8> {
        let bit_size = word_count.saturating_mul(64);
        let mut out = Vec::with_capacity(20);
        out.extend_from_slice(&bit_size.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&pack_rlw(true, u64::from(word_count), 0).to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    fn build_signed_bitmap(type_bitmaps: [&[u8]; 4], commit_entries: &[(u32, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&BITMAP_MAGIC);
        bytes.extend_from_slice(&BITMAP_VERSION.to_be_bytes());
        bytes.extend_from_slice(&BITMAP_OPT_FULL_DAG.to_be_bytes());
        bytes.extend_from_slice(&(commit_entries.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&[0x33u8; 20]); // pack checksum
        for tb in type_bitmaps {
            bytes.extend_from_slice(tb);
        }
        for &(commit_idx_pos, bm_bytes) in commit_entries {
            bytes.extend_from_slice(&commit_idx_pos.to_be_bytes());
            bytes.push(0); // xor_offset
            bytes.push(0); // flags
            bytes.extend_from_slice(bm_bytes);
        }
        let mut hasher = HashAlgorithm::new_for_kind(HashKind::Sha1);
        hasher.update(&bytes);
        bytes.extend_from_slice(hasher.finalize_object_hash().as_ref());
        bytes
    }

    #[test]
    fn parse_pack_bitmap_rejects_excessive_aggregate_decoded_bytes() {
        // 1. Small valid-format `.bitmap` (<10 KiB on disk) whose 300 commit
        //    entries each decode to 65,536 words (512 KiB) -> 150 MiB total,
        //    exceeding the default 128 MiB MAX_TOTAL_BITMAP_DECODED_BYTES cap.
        let empty = EwahBitmap::new().encode().expect("encode empty");
        let per_commit = encode_clean_ones_ewah(65_536);
        let commit_entries: Vec<(u32, &[u8])> = (0..300u32)
            .map(|idx| (idx, per_commit.as_slice()))
            .collect();
        let bytes = build_signed_bitmap([&empty, &empty, &empty, &empty], &commit_entries);
        assert!(
            bytes.len() < 16 * 1024,
            "crafted bitmap file should be tiny on disk (got {} bytes)",
            bytes.len()
        );

        let err = parse_pack_bitmap(&bytes, HashKind::Sha1)
            .expect_err("aggregate decoded expansion must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("aggregate decoded size")
                && err.to_string().contains("exceeds maximum limit"),
            "unexpected error: {err}"
        );

        // 2. Exact boundary check across both type bitmaps and commit bitmaps:
        //    4 type bitmaps of 1 word (8 B each = 32 B) + 2 commit bitmaps of
        //    2 words (16 B each = 32 B) = 64 decoded bytes total.
        let one_word = encode_clean_ones_ewah(1);
        let two_words = encode_clean_ones_ewah(2);
        let small = build_signed_bitmap(
            [&one_word, &one_word, &one_word, &one_word],
            &[(0, &two_words), (1, &two_words)],
        );
        let ok = parse_pack_bitmap_with_budget(&small, HashKind::Sha1, 64)
            .expect("bitmap matching exact aggregate decoded budget must succeed");
        assert_eq!(ok.commit_bitmaps.len(), 2);

        let err_commit = parse_pack_bitmap_with_budget(&small, HashKind::Sha1, 63)
            .expect_err("commit entry exceeding aggregate budget must fail closed");
        assert_eq!(err_commit.kind(), io::ErrorKind::InvalidData);

        let err_type = parse_pack_bitmap_with_budget(&small, HashKind::Sha1, 24)
            .expect_err("type bitmaps exceeding aggregate budget must fail closed");
        assert_eq!(err_type.kind(), io::ErrorKind::InvalidData);
    }
}
