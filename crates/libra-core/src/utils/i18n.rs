//! Commit and log character-encoding conversion helpers (`CSN-04` / `#762`).
//!
//! Supports Git's `i18n.commitEncoding` and `i18n.logOutputEncoding` settings,
//! canonical `encoding <charset>` commit headers, safe raw-byte commit loading
//! (without calling `String::from_utf8_unchecked` on non-UTF-8 commit objects),
//! and Git-faithful `ensure_utf8` validation.

use std::str::FromStr;

use encoding_rs::Encoding;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        commit::Commit,
        signature::{Signature, SignatureType},
        types::ObjectType,
    },
};

use crate::{
    internal::{
        config::{LocalIdentityTarget, read_cascaded_config_value_strict},
        object_format::parse_hex_for_kind,
        object_io::try_lazy_fetch_object,
        replace,
    },
    utils::{client_storage::ClientStorage, object::git_object_hash_for_kind, util},
};

/// Exact first line of Git's non-UTF-8 commit-message warning (`builtin/commit.c`).
pub const NON_UTF8_COMMIT_MESSAGE_WARNING: &str =
    "Warning: commit message did not conform to UTF-8.";

/// Resolved character encoding representation for Git `i18n.*` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedEncoding {
    /// UTF-8 (Git's default commit and log output encoding).
    Utf8,
    /// True ISO-8859-1 (Latin-1): exact 1:1 bijection between bytes `0x00..=0xFF`
    /// and Unicode scalar values `U+0000..=U+00FF` (unlike WHATWG's `ISO-8859-1`
    /// label alias which maps `0x80..=0x9F` to Windows-1252).
    Iso88591,
    /// Any other encoding supported by `encoding_rs`.
    EncodingRs(&'static Encoding),
}

/// Return `true` when `label` names UTF-8 (or is empty/whitespace).
pub fn is_utf8_encoding(label: &str) -> bool {
    let trimmed = label.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("utf-8")
        || trimmed.eq_ignore_ascii_case("utf8")
        || trimmed.eq_ignore_ascii_case("utf_8")
}

/// Normalize common Git/iconv encoding spellings (such as `ISO8859-1`, `eucJP`,
/// `shiftjis`) into labels recognised by [`resolve_encoding`] and `encoding_rs`.
fn normalize_encoding_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "eucjp" | "euc_jp" | "ujis" => "euc-jp".to_string(),
        "euckr" | "euc_kr" => "euc-kr".to_string(),
        "shiftjis" | "sjis" | "shift-jis" => "shift_jis".to_string(),
        "latin1" | "latin-1" | "l1" | "iso8859-1" | "iso88591" | "iso_8859-1"
        | "iso_8859-1:1987" | "iso-8859-1" => "iso-8859-1".to_string(),
        _ => {
            if let Some(rest) = lower.strip_prefix("iso8859-") {
                format!("iso-8859-{rest}")
            } else if let Some(rest) = lower.strip_prefix("iso_8859-") {
                format!("iso-8859-{rest}")
            } else if let Some(rest) = lower.strip_prefix("iso8859")
                && rest.chars().all(|c| c.is_ascii_digit())
                && !rest.is_empty()
            {
                format!("iso-8859-{rest}")
            } else {
                lower
            }
        }
    }
}

/// Resolve a Git/iconv encoding label into a [`ResolvedEncoding`].
///
/// Returns `None` for unrecognised encoding names.
pub fn resolve_encoding(label: &str) -> Option<ResolvedEncoding> {
    if is_utf8_encoding(label) {
        return Some(ResolvedEncoding::Utf8);
    }
    let normalized = normalize_encoding_label(label);
    if normalized == "iso-8859-1" {
        return Some(ResolvedEncoding::Iso88591);
    }
    Encoding::for_label(normalized.as_bytes()).map(|enc| {
        if enc == encoding_rs::UTF_8 {
            ResolvedEncoding::Utf8
        } else {
            ResolvedEncoding::EncodingRs(enc)
        }
    })
}

/// Return `true` when `ch` is a Unicode non-character (`U+xxFFFE`, `U+xxFFFF`,
/// or `U+FDD0..=U+FDEF`), which Git's `ensure_utf8` treats as non-conforming.
pub fn is_unicode_noncharacter(ch: char) -> bool {
    let cp = ch as u32;
    (cp & 0xFFFE) == 0xFFFE || (0xFDD0..=0xFDEF).contains(&cp)
}

/// Mirror Git's `ensure_utf8` (`commit.c`): validate UTF-8 while treating
/// Unicode non-characters (`U+xxFFFE`, `U+xxFFFF`, `U+FDD0..=U+FDEF`) as
/// non-conforming. Every byte that does not start a valid non-noncharacter
/// UTF-8 scalar is mapped from ISO-8859-1 (Latin-1) into UTF-8.
///
/// Returns `(utf8_string, had_non_utf8)`.
pub fn ensure_utf8_bytes(bytes: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len());
    let mut had_non_utf8 = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] < 0x80 {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let max_end = (i + 4).min(bytes.len());
        let mut decoded: Option<(char, usize)> = None;
        for len in 2..=(max_end - i) {
            if let Ok(s) = std::str::from_utf8(&bytes[i..i + len])
                && let Some(ch) = s.chars().next()
                && ch.len_utf8() == len
            {
                if !is_unicode_noncharacter(ch) {
                    decoded = Some((ch, len));
                }
                break;
            }
        }
        if let Some((ch, len)) = decoded {
            out.push(ch);
            i += len;
        } else {
            had_non_utf8 = true;
            out.push(char::from(bytes[i]));
            i += 1;
        }
    }
    (out, had_non_utf8)
}

/// Decode `bytes` encoded in `encoding_name` (default UTF-8) into a Rust UTF-8
/// `String`.
///
/// For `ISO-8859-1`, uses exact 1:1 byte-to-codepoint decoding. For UTF-8 or
/// unrecognised encodings, falls back cleanly without panicking.
pub fn decode_to_utf8(bytes: &[u8], encoding_name: Option<&str>) -> String {
    let resolved = encoding_name
        .and_then(resolve_encoding)
        .unwrap_or(ResolvedEncoding::Utf8);
    match resolved {
        ResolvedEncoding::Utf8 => match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(_) => String::from_utf8_lossy(bytes).into_owned(),
        },
        ResolvedEncoding::Iso88591 => bytes.iter().map(|&b| char::from(b)).collect(),
        ResolvedEncoding::EncodingRs(enc) => {
            let (cow, _) = enc.decode_without_bom_handling(bytes);
            cow.into_owned()
        }
    }
}

/// Encode a UTF-8 string into `encoding_name` (default UTF-8).
///
/// Characters unrepresentable in `ISO-8859-1` are replaced with `'?'`. For
/// `encoding_rs` encodings, uses `encode` (replacing unmappable characters).
pub fn encode_from_utf8(text: &str, encoding_name: Option<&str>) -> Vec<u8> {
    let resolved = encoding_name
        .and_then(resolve_encoding)
        .unwrap_or(ResolvedEncoding::Utf8);
    match resolved {
        ResolvedEncoding::Utf8 => text.as_bytes().to_vec(),
        ResolvedEncoding::Iso88591 => text
            .chars()
            .map(|ch| {
                let cp = ch as u32;
                if cp <= 0xFF { cp as u8 } else { b'?' }
            })
            .collect(),
        ResolvedEncoding::EncodingRs(enc) => {
            let (cow, _, _) = enc.encode(text);
            cow.into_owned()
        }
    }
}

/// Transcode `bytes` from `from_encoding` (default UTF-8) to `to_encoding`
/// (default UTF-8). When both resolve to the same encoding, returns `bytes`
/// verbatim without modification.
pub fn transcode_bytes(
    bytes: &[u8],
    from_encoding: Option<&str>,
    to_encoding: Option<&str>,
) -> Vec<u8> {
    let src = from_encoding
        .and_then(resolve_encoding)
        .unwrap_or(ResolvedEncoding::Utf8);
    let dst = to_encoding
        .and_then(resolve_encoding)
        .unwrap_or(ResolvedEncoding::Utf8);
    if src == dst {
        return bytes.to_vec();
    }
    let utf8 = decode_to_utf8(bytes, from_encoding);
    encode_from_utf8(&utf8, to_encoding)
}

/// Transcode UTF-8 display text into the effective `i18n.logOutputEncoding`
/// bytes (returning UTF-8 bytes verbatim when `output_encoding` is `None` or
/// UTF-8).
pub fn encode_log_output_bytes(text_utf8: &str, output_encoding: Option<&str>) -> Vec<u8> {
    match output_encoding {
        Some(enc) if !is_utf8_encoding(enc) => encode_from_utf8(text_utf8, Some(enc)),
        _ => text_utf8.as_bytes().to_vec(),
    }
}

/// Read the effective non-UTF-8 `i18n.commitEncoding` from cascaded config
/// (`-c` → local → global → system, supporting both SQLite and Redb).
///
/// Returns `Ok(None)` when unset, empty, or UTF-8 (matching Git's behavior of
/// omitting the `encoding` header for UTF-8 commits).
pub async fn read_commit_encoding() -> anyhow::Result<Option<String>> {
    let raw = crate::internal::config::read_cascaded_config_value_tolerant_outer(
        LocalIdentityTarget::CurrentRepo,
        "i18n.commitEncoding",
    )
    .await?;
    Ok(raw.and_then(|value| {
        let trimmed = value.trim();
        if is_utf8_encoding(trimmed) {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

/// Read the effective `i18n.logOutputEncoding` from cascaded config
/// (`-c` → local → global → system).
///
/// Mirrors Git's `git-config(1)` contract: if `i18n.logOutputEncoding` is unset
/// or empty, falls back to `i18n.commitEncoding`; if that is also unset or
/// UTF-8, returns `Ok(None)` (meaning UTF-8 output).
pub async fn read_log_output_encoding() -> anyhow::Result<Option<String>> {
    if let Some(raw) = read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "i18n.logOutputEncoding",
    )
    .await?
    {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok((!is_utf8_encoding(trimmed)).then(|| trimmed.to_string()));
        }
    }
    read_commit_encoding().await
}

/// Format an optional `encoding` header and optional `gpgsig` header prefix for
/// a commit message body in canonical Git order (`encoding` before `gpgsig`).
pub fn format_commit_headers_and_msg(
    msg: &str,
    encoding: Option<&str>,
    gpg_sig: Option<&str>,
) -> String {
    let enc_header = encoding.map(str::trim).filter(|enc| !is_utf8_encoding(enc));
    let mut out = String::new();
    if let Some(enc) = enc_header {
        out.push_str("encoding ");
        out.push_str(enc);
        out.push('\n');
    }
    if let Some(sig) = gpg_sig {
        out.push_str(sig);
        if !sig.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push('\n');
    out.push_str(msg);
    out
}

/// Build the exact unsigned commit payload bytes to be signed by GPG/SSH or
/// hashed into a commit object, including an `encoding <charset>` header and
/// raw encoded message bytes when `commit_encoding` is non-UTF-8.
pub fn build_unsigned_commit_payload_bytes(
    tree_id: &ObjectHash,
    parent_ids: &[ObjectHash],
    author: &Signature,
    committer: &Signature,
    message_utf8: &str,
    commit_encoding: Option<&str>,
) -> Result<Vec<u8>, GitError> {
    let enc_header = commit_encoding
        .map(str::trim)
        .filter(|enc| !is_utf8_encoding(enc));
    let mut payload = Vec::new();
    payload.extend_from_slice(b"tree ");
    payload.extend_from_slice(tree_id.to_string().as_bytes());
    payload.push(b'\n');
    for parent in parent_ids {
        payload.extend_from_slice(b"parent ");
        payload.extend_from_slice(parent.to_string().as_bytes());
        payload.push(b'\n');
    }
    payload.extend_from_slice(&encode_signature_line(author, enc_header)?);
    payload.push(b'\n');
    payload.extend_from_slice(&encode_signature_line(committer, enc_header)?);
    payload.push(b'\n');
    if let Some(enc) = enc_header {
        payload.extend_from_slice(b"encoding ");
        payload.extend_from_slice(enc.as_bytes());
        payload.push(b'\n');
    }
    payload.push(b'\n');
    let body_bytes = encode_from_utf8(message_utf8, enc_header);
    payload.extend_from_slice(&body_bytes);
    Ok(payload)
}

fn encode_signature_line(sig: &Signature, encoding: Option<&str>) -> Result<Vec<u8>, GitError> {
    let mut out = Vec::new();
    out.extend_from_slice(&sig.signature_type.to_bytes());
    out.push(b' ');
    out.extend_from_slice(&encode_from_utf8(&sig.name, encoding));
    out.push(b' ');
    out.push(b'<');
    out.extend_from_slice(&encode_from_utf8(&sig.email, encoding));
    out.push(b'>');
    out.push(b' ');
    out.extend_from_slice(sig.timestamp.to_string().as_bytes());
    out.push(b' ');
    out.extend_from_slice(sig.timezone.as_bytes());
    Ok(out)
}

/// Complete serialized commit object (exact Git object ID, exact raw bytes, and
/// a valid UTF-8 in-memory [`Commit`] view).
#[derive(Debug, Clone)]
pub struct EncodedCommitObject {
    pub id: ObjectHash,
    pub raw_bytes: Vec<u8>,
    pub commit: Commit,
}

/// Build an [`EncodedCommitObject`] honoring `commit_encoding` (writing
/// `encoding <charset>` before `gpgsig` and encoding the message body into the
/// configured charset when non-UTF-8).
pub fn build_encoded_commit_bytes(
    tree_id: ObjectHash,
    parent_commit_ids: Vec<ObjectHash>,
    author: Signature,
    committer: Signature,
    message_utf8: &str,
    commit_encoding: Option<&str>,
    gpgsig: Option<&str>,
) -> Result<EncodedCommitObject, GitError> {
    let enc_header = commit_encoding
        .map(str::trim)
        .filter(|enc| !is_utf8_encoding(enc));

    let mut raw_bytes = Vec::new();
    raw_bytes.extend_from_slice(b"tree ");
    raw_bytes.extend_from_slice(tree_id.to_string().as_bytes());
    raw_bytes.push(b'\n');
    for parent in &parent_commit_ids {
        raw_bytes.extend_from_slice(b"parent ");
        raw_bytes.extend_from_slice(parent.to_string().as_bytes());
        raw_bytes.push(b'\n');
    }
    raw_bytes.extend_from_slice(&encode_signature_line(&author, enc_header)?);
    raw_bytes.push(b'\n');
    raw_bytes.extend_from_slice(&encode_signature_line(&committer, enc_header)?);
    raw_bytes.push(b'\n');
    if let Some(enc) = enc_header {
        raw_bytes.extend_from_slice(b"encoding ");
        raw_bytes.extend_from_slice(enc.as_bytes());
        raw_bytes.push(b'\n');
    }
    if let Some(sig) = gpgsig {
        raw_bytes.extend_from_slice(sig.as_bytes());
        if !sig.ends_with('\n') {
            raw_bytes.push(b'\n');
        }
    }
    raw_bytes.push(b'\n');
    let encoded_body = encode_from_utf8(message_utf8, enc_header);
    raw_bytes.extend_from_slice(&encoded_body);

    let id = git_object_hash_for_kind("commit", &raw_bytes, tree_id.kind());
    let utf8_message = format_commit_headers_and_msg(message_utf8, enc_header, gpgsig);
    let commit = Commit {
        id,
        tree_id,
        parent_commit_ids,
        author,
        committer,
        message: utf8_message,
    };

    Ok(EncodedCommitObject {
        id,
        raw_bytes,
        commit,
    })
}

/// Persist an [`EncodedCommitObject`] directly to `storage` without lossy
/// UTF-8 re-serialization.
pub fn save_raw_commit_to_storage(
    storage: &ClientStorage,
    encoded: &EncodedCommitObject,
) -> Result<(), GitError> {
    storage.put(&encoded.id, &encoded.raw_bytes, ObjectType::Commit)?;
    Ok(())
}

/// Persist an [`EncodedCommitObject`] to the current repository's object store.
pub fn save_raw_commit(encoded: &EncodedCommitObject) -> Result<(), GitError> {
    let storage = util::objects_storage()?;
    save_raw_commit_to_storage(&storage, encoded)
}

/// Safely parsed raw commit object preserving exact raw bytes alongside its
/// parsed headers and `encoding` declaration. Never invokes
/// `String::from_utf8_unchecked` on unvalidated bytes.
#[derive(Debug, Clone)]
pub struct RawCommit {
    pub id: ObjectHash,
    pub tree_id: ObjectHash,
    pub parent_commit_ids: Vec<ObjectHash>,
    pub author: Signature,
    pub committer: Signature,
    pub encoding: Option<String>,
    pub gpgsig: Option<String>,
    pub has_header_blank_line: bool,
    pub raw_body: Vec<u8>,
    pub raw_bytes: Vec<u8>,
}

fn is_commit_extra_header_line(line: &[u8]) -> bool {
    let Some(space_idx) = line.iter().position(|&b| b == b' ') else {
        return false;
    };
    if space_idx == 0 {
        return false;
    }
    let name = &line[..space_idx];
    name[0].is_ascii_lowercase()
        && name
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Signature extraction outcome from raw commit bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawCommitSignature {
    Unsigned,
    Malformed,
    Present { armored: String, payload: Vec<u8> },
}

fn parse_signature_bytes_with_encoding(
    line: &[u8],
    encoding: Option<&str>,
) -> Result<Signature, GitError> {
    let malformed = |what: &str| {
        GitError::InvalidSignatureType(format!(
            "malformed signature line ({what}): {:?}",
            String::from_utf8_lossy(line)
        ))
    };
    let role_end = line
        .iter()
        .position(|&b| b == b' ')
        .ok_or_else(|| malformed("missing role separator"))?;
    let role_str = std::str::from_utf8(&line[..role_end]).map_err(|_| malformed("role"))?;
    let signature_type = SignatureType::from_str(role_str)?;

    let email_start = line[role_end + 1..]
        .iter()
        .position(|&b| b == b'<')
        .map(|rel| role_end + 1 + rel)
        .ok_or_else(|| malformed("missing '<' before email"))?;
    let email_end = line[email_start + 1..]
        .iter()
        .position(|&b| b == b'>')
        .map(|rel| email_start + 1 + rel)
        .ok_or_else(|| malformed("missing '>' after email"))?;

    let name_bytes = &line[role_end + 1..email_start];
    let name_bytes = match name_bytes.strip_suffix(b" ") {
        Some(stripped) => stripped,
        None if name_bytes.is_empty() => name_bytes,
        None => return Err(malformed("missing space before '<'")),
    };
    let name = decode_to_utf8(name_bytes, encoding);
    let email = decode_to_utf8(&line[email_start + 1..email_end], encoding);

    if line.get(email_end + 1) != Some(&b' ') {
        return Err(malformed("missing space after email"));
    }
    let rest = &line[email_end + 2..];
    let ts_end = rest
        .iter()
        .position(|&b| b == b' ')
        .ok_or_else(|| malformed("missing timezone separator"))?;
    let ts_str = std::str::from_utf8(&rest[..ts_end]).map_err(|_| malformed("timestamp"))?;
    let timestamp = ts_str
        .parse::<usize>()
        .map_err(|_| malformed("non-numeric timestamp"))?;
    let tz_str = std::str::from_utf8(&rest[ts_end + 1..]).map_err(|_| malformed("timezone"))?;
    let tz_bytes = tz_str.as_bytes();
    let tz_ok = tz_bytes.len() == 5
        && (tz_bytes[0] == b'+' || tz_bytes[0] == b'-')
        && tz_bytes[1..].iter().all(u8::is_ascii_digit);
    if !tz_ok {
        return Err(malformed("timezone is not [+-]HHMM"));
    }

    Ok(Signature {
        signature_type,
        name,
        email,
        timestamp,
        timezone: tz_str.to_string(),
    })
}

impl RawCommit {
    /// Parse raw commit object bytes safely without invoking
    /// `String::from_utf8_unchecked`.
    pub fn from_bytes(data: &[u8], id: ObjectHash) -> Result<Self, GitError> {
        let kind = id.kind();

        let tree_end = data
            .iter()
            .position(|&b| b == b'\n')
            .ok_or(GitError::InvalidCommitObject)?;
        let tree_hex_bytes = data[..tree_end]
            .strip_prefix(b"tree ")
            .ok_or(GitError::InvalidCommitObject)?;
        let tree_hex = std::str::from_utf8(tree_hex_bytes)
            .map_err(|_| GitError::InvalidHashValue("commit tree id is not UTF-8".to_string()))?;
        let tree_id = parse_hex_for_kind(kind, tree_hex)
            .map_err(|e| GitError::InvalidHashValue(format!("commit tree id: {e}")))?;

        let mut pos = tree_end + 1;
        let mut parent_commit_ids = Vec::new();
        while pos < data.len() {
            let line_end = data[pos..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|rel| pos + rel)
                .ok_or(GitError::InvalidCommitObject)?;
            let line = &data[pos..line_end];
            if let Some(parent_hex_bytes) = line.strip_prefix(b"parent ") {
                let parent_hex = std::str::from_utf8(parent_hex_bytes).map_err(|_| {
                    GitError::InvalidHashValue("commit parent id is not UTF-8".to_string())
                })?;
                let parent_oid = parse_hex_for_kind(kind, parent_hex)
                    .map_err(|e| GitError::InvalidHashValue(format!("commit parent id: {e}")))?;
                parent_commit_ids.push(parent_oid);
                pos = line_end + 1;
            } else if line.starts_with(b"author ") {
                break;
            } else {
                return Err(GitError::InvalidCommitObject);
            }
        }

        let author_end = data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel)
            .ok_or(GitError::InvalidCommitObject)?;
        let author_line = &data[pos..author_end];
        if !author_line.starts_with(b"author ") {
            return Err(GitError::InvalidCommitObject);
        }
        pos = author_end + 1;

        let committer_end = data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel)
            .ok_or(GitError::InvalidCommitObject)?;
        let committer_line = &data[pos..committer_end];
        if !committer_line.starts_with(b"committer ") {
            return Err(GitError::InvalidCommitObject);
        }
        pos = committer_end + 1;

        // Verify whether a valid extra-header section terminated by a blank
        // line (`\n`) exists before consuming any lines after `committer`, so
        // synthetic commit objects built without the blank-line separator
        // (`Commit::from_tree_id`) retain their body verbatim.
        let mut scan = pos;
        let mut found_blank = false;
        while scan < data.len() {
            if data[scan] == b'\n' {
                found_blank = true;
                break;
            }
            if data[scan] == b' ' {
                break;
            }
            let line_end = data[scan..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|rel| scan + rel + 1)
                .unwrap_or(data.len());
            let first_line = data[scan..line_end]
                .strip_suffix(b"\n")
                .unwrap_or(&data[scan..line_end]);
            if !is_commit_extra_header_line(first_line) {
                break;
            }
            scan = line_end;
            while scan < data.len() && data[scan] == b' ' {
                let cont_end = data[scan..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|rel| scan + rel + 1)
                    .unwrap_or(data.len());
                scan = cont_end;
            }
        }

        // Parse optional extra headers (`encoding`, `gpgsig`, `gpgsig-sha256`,
        // `mergetag`, etc.) up to the separating blank line.
        let mut encoding: Option<String> = None;
        let mut gpgsig: Option<String> = None;
        if found_blank {
            while pos < data.len() {
                if data[pos] == b'\n' {
                    pos += 1;
                    break;
                }
                if data[pos] == b' ' {
                    break;
                }
                let header_start = pos;
                let line_end = data[pos..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|rel| pos + rel + 1)
                    .unwrap_or(data.len());
                let first_line = data[pos..line_end]
                    .strip_suffix(b"\n")
                    .unwrap_or(&data[pos..line_end]);
                pos = line_end;
                while pos < data.len() && data[pos] == b' ' {
                    let cont_end = data[pos..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map(|rel| pos + rel + 1)
                        .unwrap_or(data.len());
                    pos = cont_end;
                }
                if let Some(enc_raw) = first_line.strip_prefix(b"encoding ") {
                    let enc_str = String::from_utf8_lossy(enc_raw).trim().to_string();
                    if !enc_str.is_empty() {
                        encoding = Some(enc_str);
                    }
                } else if first_line.starts_with(b"gpgsig ")
                    || first_line.starts_with(b"gpgsig-sha256 ")
                {
                    let block = &data[header_start..pos];
                    let block_str = String::from_utf8_lossy(block)
                        .trim_end_matches('\n')
                        .to_string();
                    gpgsig = Some(block_str);
                }
            }
        }

        let raw_body = data.get(pos..).unwrap_or(&[]).to_vec();
        let author = parse_signature_bytes_with_encoding(author_line, encoding.as_deref())?;
        let committer = parse_signature_bytes_with_encoding(committer_line, encoding.as_deref())?;

        Ok(Self {
            id,
            tree_id,
            parent_commit_ids,
            author,
            committer,
            encoding,
            gpgsig,
            has_header_blank_line: found_blank,
            raw_body,
            raw_bytes: data.to_vec(),
        })
    }

    /// Decode the raw commit message body into valid UTF-8 using the commit's
    /// `encoding` header (defaulting to UTF-8).
    pub fn decode_body_utf8(&self) -> String {
        decode_to_utf8(&self.raw_body, self.encoding.as_deref())
    }

    /// Transcode the raw commit message body from the commit's `encoding`
    /// header into `output_encoding` (default UTF-8).
    pub fn transcode_body(&self, output_encoding: Option<&str>) -> Vec<u8> {
        transcode_bytes(&self.raw_body, self.encoding.as_deref(), output_encoding)
    }

    /// Build a valid UTF-8 `git_internal::Commit` view of this commit.
    pub fn to_decoded_commit(&self) -> Commit {
        let body_utf8 = self.decode_body_utf8();
        let formatted_msg =
            if self.has_header_blank_line || self.encoding.is_some() || self.gpgsig.is_some() {
                format_commit_headers_and_msg(
                    &body_utf8,
                    self.encoding.as_deref(),
                    self.gpgsig.as_deref(),
                )
            } else {
                body_utf8
            };
        Commit {
            id: self.id,
            tree_id: self.tree_id,
            parent_commit_ids: self.parent_commit_ids.clone(),
            author: self.author.clone(),
            committer: self.committer.clone(),
            message: formatted_msg,
        }
    }

    /// Extract the `gpgsig` / `gpgsig-sha256` signature block and the exact
    /// unsigned payload bytes (preserving `encoding` and all other headers plus
    /// exact raw body bytes) directly from [`Self::raw_bytes`].
    pub fn extract_signature_and_payload(&self) -> RawCommitSignature {
        extract_raw_commit_signature_and_payload(&self.raw_bytes)
    }
}

/// Extract a commit's `gpgsig` / `gpgsig-sha256` header and exact unsigned
/// payload bytes directly from raw commit object bytes (preserving `encoding`
/// headers and raw non-UTF-8 body bytes verbatim).
pub fn extract_raw_commit_signature_and_payload(data: &[u8]) -> RawCommitSignature {
    let mut pos = 0usize;
    let mut payload = Vec::with_capacity(data.len());
    let mut found_sig: Option<String> = None;
    let mut duplicate_sig = false;

    while pos < data.len() {
        if data[pos] == b'\n' {
            // Blank line ends headers; everything from here onward is separator + body.
            break;
        }
        if data[pos] == b' ' {
            break;
        }
        let header_start = pos;
        let line_end = data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel + 1)
            .unwrap_or(data.len());
        let first_line = data[pos..line_end]
            .strip_suffix(b"\n")
            .unwrap_or(&data[pos..line_end]);
        pos = line_end;

        let mut continuation_lines: Vec<&[u8]> = Vec::new();
        while pos < data.len() && data[pos] == b' ' {
            let cont_end = data[pos..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|rel| pos + rel + 1)
                .unwrap_or(data.len());
            let cont_line = data[pos..cont_end]
                .strip_suffix(b"\n")
                .unwrap_or(&data[pos..cont_end]);
            continuation_lines.push(cont_line.strip_prefix(b" ").unwrap_or(cont_line));
            pos = cont_end;
        }

        let sig_first_line = first_line
            .strip_prefix(b"gpgsig ")
            .or_else(|| first_line.strip_prefix(b"gpgsig-sha256 "));
        if let Some(first_sig) = sig_first_line {
            if found_sig.is_some() {
                duplicate_sig = true;
            } else {
                let Ok(first_str) = std::str::from_utf8(first_sig) else {
                    return RawCommitSignature::Malformed;
                };
                let mut armored = String::from(first_str);
                for cont in continuation_lines {
                    let Ok(cont_str) = std::str::from_utf8(cont) else {
                        return RawCommitSignature::Malformed;
                    };
                    armored.push('\n');
                    armored.push_str(cont_str);
                }
                if !armored.ends_with('\n') {
                    armored.push('\n');
                }
                found_sig = Some(armored);
            }
        } else {
            payload.extend_from_slice(&data[header_start..pos]);
        }
    }

    if duplicate_sig {
        return RawCommitSignature::Malformed;
    }
    let Some(armored) = found_sig else {
        return RawCommitSignature::Unsigned;
    };
    payload.extend_from_slice(&data[pos..]);
    RawCommitSignature::Present { armored, payload }
}

/// Load a commit safely from the current repository's object store (honoring
/// `refs/replace/*` and promisor lazy-fetch) without calling
/// `String::from_utf8_unchecked` on non-UTF-8 commit objects.
pub fn load_raw_commit(hash: &ObjectHash) -> Result<RawCommit, GitError> {
    let resolved = replace::resolve(*hash);
    let storage = util::try_objects_storage().map_err(GitError::IOError)?;
    let data = match storage.get(&resolved) {
        Ok(data) => data,
        Err(error) => {
            if try_lazy_fetch_object(&resolved) {
                storage.get(&resolved)?
            } else {
                return Err(error);
            }
        }
    };
    RawCommit::from_bytes(&data, resolved)
}

/// Load a commit safely and decode its author/committer/message from any
/// `encoding` header into a valid UTF-8 [`Commit`].
pub fn load_commit_decoded(hash: &ObjectHash) -> Result<Commit, GitError> {
    load_raw_commit(hash).map(|raw| raw.to_decoded_commit())
}

#[cfg(test)]
mod tests {
    use git_internal::hash::HashKind;

    use super::*;

    #[test]
    fn resolve_encoding_handles_git_aliases_and_true_iso8859_1() {
        assert_eq!(resolve_encoding(""), Some(ResolvedEncoding::Utf8));
        assert_eq!(resolve_encoding("UTF-8"), Some(ResolvedEncoding::Utf8));
        assert_eq!(resolve_encoding("utf8"), Some(ResolvedEncoding::Utf8));
        assert_eq!(
            resolve_encoding("ISO-8859-1"),
            Some(ResolvedEncoding::Iso88591)
        );
        assert_eq!(
            resolve_encoding("iso8859-1"),
            Some(ResolvedEncoding::Iso88591)
        );
        assert_eq!(resolve_encoding("latin1"), Some(ResolvedEncoding::Iso88591));
        assert!(matches!(
            resolve_encoding("eucJP"),
            Some(ResolvedEncoding::EncodingRs(enc)) if enc == encoding_rs::EUC_JP
        ));
        assert!(matches!(
            resolve_encoding("Shift_JIS"),
            Some(ResolvedEncoding::EncodingRs(enc)) if enc == encoding_rs::SHIFT_JIS
        ));
        assert_eq!(resolve_encoding("nonexistent-encoding-xyz"), None);

        // ISO-8859-1 must map 0x80..=0xFF 1:1 (including 0x80 -> U+0080 and 0xE9 -> é).
        let decoded = decode_to_utf8(&[0x63, 0x61, 0x66, 0xE9, 0x80], Some("ISO-8859-1"));
        assert_eq!(decoded, "caf\u{00e9}\u{0080}");
        let encoded = encode_from_utf8(&decoded, Some("ISO-8859-1"));
        assert_eq!(encoded, vec![0x63, 0x61, 0x66, 0xE9, 0x80]);
    }

    #[test]
    fn transcode_round_trips_iso8859_1_and_eucjp() {
        let iso_bytes = b"ISO8859-1 \xe4\xf6\xfc\n";
        let utf8 = transcode_bytes(iso_bytes, Some("ISO-8859-1"), Some("UTF-8"));
        assert_eq!(utf8, "ISO8859-1 äöü\n".as_bytes());
        let back = transcode_bytes(&utf8, Some("UTF-8"), Some("ISO-8859-1"));
        assert_eq!(back, iso_bytes);
        // Same-encoding fast path returns verbatim bytes.
        assert_eq!(
            transcode_bytes(iso_bytes, Some("ISO-8859-1"), Some("latin1")),
            iso_bytes
        );

        // EUC-JP "日本語" (0xC6 0xFC 0xCB 0xDC 0xB8 0xEC)
        let eucjp = [0xC6, 0xFC, 0xCB, 0xDC, 0xB8, 0xEC];
        let utf8_jp = decode_to_utf8(&eucjp, Some("eucJP"));
        assert_eq!(utf8_jp, "日本語");
        assert_eq!(encode_from_utf8(&utf8_jp, Some("eucJP")), eucjp);
    }

    #[test]
    fn raw_commit_round_trip_with_encoding_and_signature() {
        let tree_id = ObjectHash::new_for_kind(HashKind::Sha1, &[1u8; 20]);
        let author = Signature {
            signature_type: SignatureType::Author,
            name: "Test".to_string(),
            email: "test@example.com".to_string(),
            timestamp: 1_700_000_000,
            timezone: "+0000".to_string(),
        };
        let committer = Signature {
            signature_type: SignatureType::Committer,
            name: "Test".to_string(),
            email: "test@example.com".to_string(),
            timestamp: 1_700_000_000,
            timezone: "+0000".to_string(),
        };
        let expected_payload = build_unsigned_commit_payload_bytes(
            &tree_id,
            &[],
            &author,
            &committer,
            "café\n",
            Some("ISO-8859-1"),
        )
        .expect("payload");
        assert!(
            expected_payload
                .windows(19)
                .any(|w| w == b"encoding ISO-8859-1")
        );
        assert!(expected_payload.ends_with(b"\n\ncaf\xe9\n"));

        let sig = "gpgsig -----BEGIN PGP SIGNATURE-----\n abc\n -----END PGP SIGNATURE-----";
        let encoded = build_encoded_commit_bytes(
            tree_id,
            vec![],
            author,
            committer,
            "café\n",
            Some("ISO-8859-1"),
            Some(sig),
        )
        .expect("encode");

        let raw = RawCommit::from_bytes(&encoded.raw_bytes, encoded.id).expect("parse raw");
        assert_eq!(raw.encoding.as_deref(), Some("ISO-8859-1"));
        assert_eq!(raw.raw_body, b"caf\xe9\n");
        assert_eq!(raw.decode_body_utf8(), "café\n");
        assert_eq!(raw.transcode_body(None), "café\n".as_bytes());
        assert_eq!(raw.transcode_body(Some("ISO-8859-1")), b"caf\xe9\n");

        match raw.extract_signature_and_payload() {
            RawCommitSignature::Present { armored, payload } => {
                assert_eq!(
                    armored,
                    "-----BEGIN PGP SIGNATURE-----\nabc\n-----END PGP SIGNATURE-----\n"
                );
                assert_eq!(payload, expected_payload);
            }
            other => panic!("expected signature, got {other:?}"),
        }
    }

    #[test]
    fn raw_commit_handles_standard_headers_and_synthetic_commits_without_blank_line() {
        use git_internal::internal::object::ObjectTrait;

        let tree_id = ObjectHash::from_bytes(&[0x33u8; 20]).expect("tree oid");
        let author = Signature {
            signature_type: SignatureType::Author,
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            timestamp: 10,
            timezone: "+0000".to_string(),
        };
        let committer = Signature {
            signature_type: SignatureType::Committer,
            ..author.clone()
        };

        // 1. Standard commit with blank-line separator before body.
        let standard = build_encoded_commit_bytes(
            tree_id,
            vec![],
            author.clone(),
            committer.clone(),
            "Hello\n",
            None,
            None,
        )
        .expect("encode standard");
        let raw_std = RawCommit::from_bytes(&standard.raw_bytes, standard.id).expect("parse std");
        assert!(raw_std.has_header_blank_line);
        assert_eq!(raw_std.raw_body, b"Hello\n");
        assert_eq!(raw_std.to_decoded_commit().message, "\nHello\n");

        // 2. Commit with encoding + gpgsig + blank-line separator.
        let sig = "gpgsig -----BEGIN PGP SIGNATURE-----\n xyz\n -----END PGP SIGNATURE-----";
        let signed = build_encoded_commit_bytes(
            tree_id,
            vec![],
            author.clone(),
            committer.clone(),
            "Body\n",
            Some("ISO-8859-1"),
            Some(sig),
        )
        .expect("encode signed");
        let raw_signed = RawCommit::from_bytes(&signed.raw_bytes, signed.id).expect("parse signed");
        assert!(raw_signed.has_header_blank_line);
        assert_eq!(raw_signed.encoding.as_deref(), Some("ISO-8859-1"));
        assert!(raw_signed.gpgsig.is_some());
        assert_eq!(raw_signed.raw_body, b"Body\n");

        // 3. Synthetic commits built via `Commit::from_tree_id` without a leading `\n`.
        for body in ["M\n", "root commit\n"] {
            let synthetic = Commit::from_tree_id(tree_id, Vec::new(), body);
            let bytes = synthetic.to_data().expect("serialize synthetic commit");
            let raw_syn = RawCommit::from_bytes(&bytes, synthetic.id).expect("parse synthetic");
            assert!(!raw_syn.has_header_blank_line, "body={body:?}");
            assert!(raw_syn.encoding.is_none());
            assert!(raw_syn.gpgsig.is_none());
            assert_eq!(raw_syn.raw_body, body.as_bytes());
            assert_eq!(raw_syn.to_decoded_commit().message, body);
        }
    }
}
