//! Shared Git v2 bundle header and pack validation helpers (`MEM16-04`).
//!
//! Used by both [`crate::bundle_client`] and the root `libra bundle` command.

use std::{collections::HashSet, fs, io::Read, path::Path};

use git_internal::hash::ObjectHash;
use libra_core::{
    internal::object_format,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        util,
    },
};

pub const BUNDLE_SIGNATURE_V2: &str = "# v2 git bundle";
pub const MAX_BUNDLE_BYTES: u64 = 1 << 30;

/// The parsed text header of a bundle.
#[derive(Debug, Clone)]
pub struct BundleHeader {
    pub prerequisites: Vec<(String, String)>,
    pub heads: Vec<(String, String)>,
    /// Byte offset where the pack begins (just after the blank line).
    pub pack_offset: usize,
}

/// A bundle that cannot be read is a verification failure (exit 1), matching
/// `git bundle verify` — only usage errors use 128.
pub fn read_err(error: std::io::Error, exit_code: i32) -> CliError {
    CliError::fatal(format!("failed to read bundle: {error}"))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

pub fn read_bundle_bounded(file: &Path, exit_code: i32) -> CliResult<Vec<u8>> {
    let input = fs::File::open(file).map_err(|error| read_err(error, exit_code))?;
    let size = input
        .metadata()
        .map_err(|error| read_err(error, exit_code))?
        .len();
    if size > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle '{}' exceeds the {}-byte safety limit",
            file.display(),
            MAX_BUNDLE_BYTES
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    let mut bytes = Vec::with_capacity(size.min(8 << 20) as usize);
    let mut limited = input.take(MAX_BUNDLE_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| read_err(error, exit_code))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle '{}' grew beyond the {}-byte safety limit while reading",
            file.display(),
            MAX_BUNDLE_BYTES
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    Ok(bytes)
}

pub fn verify_prerequisites(header: &BundleHeader, exit_code: i32) -> CliResult<()> {
    let storage = util::objects_storage()?;
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for (oid, _) in &header.prerequisites {
        if !seen.insert(oid.as_str()) {
            continue;
        }
        match object_format::parse_repo_oid(oid) {
            Ok(hash) if storage.get_object_type_bounded(&hash).is_ok() => {}
            _ => missing.push(oid.clone()),
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(CliError::fatal(format!(
        "bundle requires objects this repository does not have:\n  {}",
        missing.join("\n  ")
    ))
    .with_exit_code(exit_code)
    .with_stable_code(StableErrorCode::CliInvalidTarget))
}

pub fn validate_bundle_pack(pack: &[u8], exit_code: i32) -> CliResult<ObjectHash> {
    let hash_len = git_internal::hash::get_hash_kind().size();
    if pack.len() < 12 + hash_len || &pack[0..4] != b"PACK" || pack[4..8] != [0, 0, 0, 2] {
        return Err(
            CliError::fatal("bundle pack is missing or not a version-2 pack".to_string())
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }
    let payload_len = pack.len() - hash_len;
    let expected =
        ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &pack[payload_len..])
            .map_err(|error| {
                CliError::fatal(format!(
                    "bundle pack has an invalid checksum trailer: {error}"
                ))
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
    let actual =
        ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &pack[..payload_len]);
    if actual != expected {
        return Err(CliError::fatal(format!(
            "bundle pack checksum mismatch: expected {expected}, computed {actual}"
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    Ok(expected)
}

/// Parse the text header up to the blank line that precedes the pack.
pub fn parse_header(bytes: &[u8], exit_code: i32) -> CliResult<BundleHeader> {
    // A malformed bundle is a verification failure (exit 1), matching
    // `git bundle verify` — exit 128 is reserved for usage errors.
    let invalid = |message: &str| {
        CliError::fatal(format!("not a valid bundle: {message}"))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    };

    let mut prerequisites = Vec::new();
    let mut heads = Vec::new();
    let mut head_names = HashSet::new();
    let mut offset = 0usize;
    let mut first_line = true;

    loop {
        let Some(nl) = bytes[offset..].iter().position(|&b| b == b'\n') else {
            return Err(invalid("missing header terminator"));
        };
        let line = &bytes[offset..offset + nl];
        let next = offset + nl + 1;

        if first_line {
            if line != BUNDLE_SIGNATURE_V2.as_bytes() {
                if line.starts_with(b"# v3 git bundle") {
                    return Err(invalid("v3 bundles are not supported"));
                }
                return Err(invalid("missing `# v2 git bundle` signature"));
            }
            first_line = false;
            offset = next;
            continue;
        }

        if line.is_empty() {
            // Blank line: header ends, pack begins.
            if heads.is_empty() {
                return Err(invalid("header advertises no heads"));
            }
            return Ok(BundleHeader {
                prerequisites,
                heads,
                pack_offset: next,
            });
        }

        let text = std::str::from_utf8(line).map_err(|_| invalid("non-UTF-8 header line"))?;
        if let Some(rest) = text.strip_prefix('-') {
            // Prerequisite: `-<oid> [comment]`.
            let (oid, comment) = split_oid_rest(rest);
            object_format::parse_repo_oid(&oid)
                .map_err(|_| invalid(&format!("invalid prerequisite object id '{oid}'")))?;
            prerequisites.push((oid, comment));
        } else {
            let (oid, name) = split_oid_rest(text);
            object_format::parse_repo_oid(&oid)
                .map_err(|_| invalid(&format!("invalid head object id '{oid}'")))?;
            if name != "HEAD" && (!name.starts_with("refs/") || !util::is_valid_refname(&name)) {
                return Err(invalid(&format!("invalid advertised ref '{name}'")));
            }
            if !head_names.insert(name.clone()) {
                return Err(invalid(&format!("duplicate advertised ref '{name}'")));
            }
            heads.push((oid, name));
        }
        offset = next;
    }
}

/// Split a header line into its leading oid and the remaining label/comment.
fn split_oid_rest(line: &str) -> (String, String) {
    match line.split_once(' ') {
        Some((oid, rest)) => (oid.to_string(), rest.to_string()),
        None => (line.to_string(), String::new()),
    }
}
