//! `libra mktag` — read a raw tag object description from standard input,
//! validate its framing/strict fsck rules, store the exact raw payload as a
//! `Tag` object, and print its object ID.
//!
//! Plumbing command supporting `#1052` (`TC-2931`) and `t6050-replace.sh#20`
//! (`TC-3025`).

use std::io::{self, Read, Write};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::object::types::ObjectType,
};
use serde::Serialize;

use crate::utils::{
    client_storage::ClientStorage,
    error::{CliError, CliResult, StableErrorCode},
    output::{OutputConfig, emit_json_data},
    util,
};

/// Maximum tag payload size accepted on standard input (16 MiB).
const MAX_MKTAG_BYTES: usize = 16 * 1024 * 1024;

/// `--help` examples (cross-cutting EXAMPLES contract).
pub const MKTAG_EXAMPLES: &str = "\
EXAMPLES:
    libra mktag < tag.txt                  Validate and store a tag object from stdin
    libra mktag --no-strict < tag.txt      Bypass strict fsck and target checks
    libra mktag --json < tag.txt           Emit the created tag object ID as JSON";

/// Create a tag object from stdin with extra validation.
#[derive(Parser, Debug)]
#[command(about = "Create a tag object with extra validation")]
#[command(after_help = MKTAG_EXAMPLES)]
pub struct MktagArgs {
    /// Enable strict validation of tag headers and target object (default).
    #[clap(long = "strict", overrides_with_all = ["strict", "no_strict"])]
    pub strict: bool,

    /// Disable strict fsck header and target object existence/type checks.
    #[clap(long = "no-strict", overrides_with_all = ["strict", "no_strict"])]
    pub no_strict: bool,
}

impl MktagArgs {
    /// Return whether strict mode is active (default on; `--strict`/`--no-strict`
    /// follow last-one-wins semantics).
    pub fn is_strict(&self) -> bool {
        !self.no_strict
    }
}

#[derive(Debug, Serialize)]
struct MktagOutput {
    tag: String,
}

/// CLI entry point for `libra mktag`.
pub async fn execute(args: MktagArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point for `libra mktag`.
///
/// # Side Effects
/// - Reads raw tag object bytes from standard input (capped at 16 MiB) and
///   writes the resulting `ObjectType::Tag` object into the repository's object
///   store without normalizing away raw payload bytes.
/// - Prints the new tag object ID to stdout (or a JSON envelope when
///   `output.is_json()`).
///
/// # Errors
/// - Fails with `RepoNotFound` when invoked outside a Libra repository.
/// - Fails with exit 128 on I/O errors, inputs exceeding 16 MiB, malformed tag
///   framing, or (in `--strict` mode) fsck/target-object validation failures.
pub async fn execute_safe(args: MktagArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let storage = util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    let hash_kind = git_internal::hash::get_hash_kind();

    let raw = {
        let stdin = io::stdin();
        let mut handle = stdin.lock();
        read_tag_input_bounded(&mut handle, MAX_MKTAG_BYTES)?
    };

    let mut stderr = io::stderr();
    let tag_id = run_mktag_bytes(
        &raw,
        args.is_strict(),
        &storage,
        hash_kind,
        !output.quiet,
        &mut stderr,
    )?;

    if output.is_json() {
        emit_json_data(
            "mktag",
            &MktagOutput {
                tag: tag_id.to_string(),
            },
            output,
        )?;
    } else if !output.quiet {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        writeln!(out, "{tag_id}").map_err(|err| {
            CliError::io(format!("failed to write mktag output: {err}")).with_exit_code(128)
        })?;
        out.flush().map_err(|err| {
            CliError::io(format!("failed to flush mktag output: {err}")).with_exit_code(128)
        })?;
    }

    Ok(())
}

fn read_tag_input_bounded<R: Read>(reader: &mut R, max_bytes: usize) -> CliResult<Vec<u8>> {
    let mut raw = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader.take(limit).read_to_end(&mut raw).map_err(|err| {
        CliError::fatal(format!("failed to read tag input from stdin: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })?;
    if raw.len() > max_bytes {
        return Err(CliError::fatal(format!(
            "tag input exceeds maximum size ({max_bytes} bytes)"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }
    Ok(raw)
}

fn mktag_fatal(message: impl Into<String>, code: StableErrorCode) -> CliError {
    CliError::fatal(message)
        .with_stable_code(code)
        .with_exit_code(128)
}

fn run_mktag_bytes(
    raw: &[u8],
    strict: bool,
    storage: &ClientStorage,
    hash_kind: HashKind,
    emit_warnings: bool,
    warn_writer: &mut impl Write,
) -> CliResult<ObjectHash> {
    let (lines, target_oid, declared_type) = parse_basic_tag_framing(raw, hash_kind)?;

    let mut fsck_issues: Vec<(&'static str, String)> = Vec::new();
    let tag_name = &lines[2][4..];
    if !is_valid_tag_name_bytes(tag_name) {
        let display = String::from_utf8_lossy(tag_name);
        fsck_issues.push(("badTagName", format!("invalid 'tag' name: {display}")));
    }

    if lines.len() < 4 {
        fsck_issues.push((
            "missingTaggerEntry",
            "invalid format - expected 'tagger' line".to_string(),
        ));
    } else {
        if let Some(tagger_rest) = lines[3].strip_prefix(b"tagger ") {
            if let Err((msg_id, detail)) = validate_tagger_ident_bytes(tagger_rest) {
                fsck_issues.push((msg_id, detail));
            }
        } else {
            fsck_issues.push((
                "missingTaggerEntry",
                "invalid format - expected 'tagger' line".to_string(),
            ));
        }

        if lines.len() > 4 {
            fsck_issues.push((
                "extraHeaderEntry",
                "invalid format - extra header(s) after 'tagger'".to_string(),
            ));
        }
    }

    if !fsck_issues.is_empty() {
        if strict {
            let (msg_id, detail) = &fsck_issues[0];
            return Err(mktag_fatal(
                format!("tag input does not pass fsck: {msg_id}: {detail}"),
                StableErrorCode::CliInvalidArguments,
            ));
        }
        if emit_warnings {
            for (msg_id, detail) in &fsck_issues {
                let _ = writeln!(
                    warn_writer,
                    "warning: tag input does not pass fsck: {msg_id}: {detail}"
                );
            }
        }
    }

    if strict {
        validate_strict_target_object(storage, &target_oid, declared_type)?;
    }

    let tag_id = ObjectHash::from_type_and_data_for_kind(hash_kind, ObjectType::Tag, raw).map_err(
        |err| {
            mktag_fatal(
                format!("failed to hash tag object: {err}"),
                StableErrorCode::InternalInvariant,
            )
        },
    )?;
    storage.put(&tag_id, raw, ObjectType::Tag).map_err(|err| {
        mktag_fatal(
            format!("failed to store tag object '{tag_id}': {err}"),
            StableErrorCode::IoWriteFailed,
        )
    })?;

    Ok(tag_id)
}

fn parse_basic_tag_framing(
    raw: &[u8],
    hash_kind: HashKind,
) -> CliResult<(Vec<&[u8]>, ObjectHash, ObjectType)> {
    if raw.is_empty() {
        return Err(mktag_fatal(
            "tag input does not pass fsck: unterminatedHeader: unterminated header",
            StableErrorCode::CliInvalidArguments,
        ));
    }

    let header_bytes = if let Some(pos) = raw.windows(2).position(|w| w == b"\n\n") {
        if pos == 0 {
            return Err(mktag_fatal(
                "tag input does not pass fsck: missingObject: invalid format - expected 'object' line",
                StableErrorCode::CliInvalidArguments,
            ));
        }
        &raw[..pos]
    } else if raw.ends_with(b"\n") {
        &raw[..raw.len() - 1]
    } else {
        return Err(mktag_fatal(
            "tag input does not pass fsck: unterminatedHeader: unterminated header",
            StableErrorCode::CliInvalidArguments,
        ));
    };

    if header_bytes.contains(&0u8) {
        return Err(mktag_fatal(
            "tag header contains NUL byte",
            StableErrorCode::CliInvalidArguments,
        ));
    }

    let lines: Vec<&[u8]> = header_bytes.split(|&b| b == b'\n').collect();
    if lines.is_empty() {
        return Err(mktag_fatal(
            "tag input does not pass fsck: missingObject: invalid format - expected 'object' line",
            StableErrorCode::CliInvalidArguments,
        ));
    }

    let Some(oid_bytes) = lines[0].strip_prefix(b"object ") else {
        return Err(mktag_fatal(
            "tag input does not pass fsck: missingObject: invalid format - expected 'object' line",
            StableErrorCode::CliInvalidArguments,
        ));
    };
    let oid_str = std::str::from_utf8(oid_bytes).map_err(|_| {
        mktag_fatal(
            "tag input does not pass fsck: badObjectSha1: invalid 'object' hash",
            StableErrorCode::CliInvalidArguments,
        )
    })?;
    if oid_str.len() != hash_kind.hex_len() {
        return Err(mktag_fatal(
            format!(
                "tag input does not pass fsck: badObjectSha1: invalid 'object' hash length (expected {} hex chars for {hash_kind})",
                hash_kind.hex_len()
            ),
            StableErrorCode::CliInvalidArguments,
        ));
    }
    let target_oid = ObjectHash::from_hex_for_kind(hash_kind, oid_str).map_err(|_| {
        mktag_fatal(
            format!(
                "tag input does not pass fsck: badObjectSha1: invalid 'object' hash '{oid_str}'"
            ),
            StableErrorCode::CliInvalidArguments,
        )
    })?;

    let Some(type_bytes) = lines.get(1).and_then(|line| line.strip_prefix(b"type ")) else {
        return Err(mktag_fatal(
            "tag input does not pass fsck: missingTypeEntry: invalid format - expected 'type' line",
            StableErrorCode::CliInvalidArguments,
        ));
    };
    let declared_type = match type_bytes {
        b"commit" => ObjectType::Commit,
        b"tree" => ObjectType::Tree,
        b"blob" => ObjectType::Blob,
        b"tag" => ObjectType::Tag,
        _ => {
            let display = String::from_utf8_lossy(type_bytes);
            return Err(mktag_fatal(
                format!("tag input does not pass fsck: badType: invalid 'type' value '{display}'"),
                StableErrorCode::CliInvalidArguments,
            ));
        }
    };

    if !lines.get(2).is_some_and(|line| line.starts_with(b"tag ")) {
        return Err(mktag_fatal(
            "tag input does not pass fsck: missingTagEntry: invalid format - expected 'tag' line",
            StableErrorCode::CliInvalidArguments,
        ));
    }

    Ok((lines, target_oid, declared_type))
}

/// Validate a tag name against Git's `check-ref-format` rules for
/// `refs/tags/<name>`, operating on raw bytes so non-ASCII UTF-8 and high-bit
/// bytes are accepted identically to Git.
fn is_valid_tag_name_bytes(name: &[u8]) -> bool {
    if name.is_empty()
        || name.starts_with(b"/")
        || name.ends_with(b"/")
        || name.ends_with(b".")
        || name.ends_with(b".lock")
        || name
            .windows(2)
            .any(|w| w == b"//" || w == b".." || w == b"@{")
    {
        return false;
    }

    if name.split(|&b| b == b'/').any(|component| {
        component.is_empty() || component.starts_with(b".") || component.ends_with(b".lock")
    }) {
        return false;
    }

    !name.iter().any(|&b| {
        b < 0x20
            || b == 0x7f
            || b == b' '
            || matches!(b, b':' | b'\\' | b'~' | b'^' | b'?' | b'*' | b'[')
    })
}

/// Validate `tagger` line suffix (`<name> <<email>> <timestamp> <±HHMM>`) using
/// Git's `fsck_ident` rules on raw bytes.
fn validate_tagger_ident_bytes(rest: &[u8]) -> Result<(), (&'static str, String)> {
    if rest.contains(&b'\r') || rest.contains(&0u8) {
        return Err((
            "badDate",
            "invalid author/committer line - control character".to_string(),
        ));
    }
    let Some(lt) = rest.iter().position(|&b| b == b'<') else {
        return Err((
            "missingEmail",
            "invalid author/committer line - missing email".to_string(),
        ));
    };
    if lt == 0 || rest[lt - 1] != b' ' {
        return Err((
            "missingSpaceBeforeEmail",
            "invalid author/committer line - missing space before email".to_string(),
        ));
    }
    let Some(gt_rel) = rest[lt + 1..].iter().position(|&b| b == b'>') else {
        return Err((
            "unterminatedEmail",
            "invalid author/committer line - unterminated email".to_string(),
        ));
    };
    let gt = lt + 1 + gt_rel;
    if rest[lt + 1..gt].contains(&b'<') {
        return Err((
            "badEmail",
            "invalid author/committer line - bad email".to_string(),
        ));
    }
    let after_email = &rest[gt + 1..];
    let Some(date_part) = after_email.strip_prefix(b" ") else {
        return Err((
            "missingSpaceBeforeDate",
            "invalid author/committer line - missing space before date".to_string(),
        ));
    };
    let Some(space_pos) = date_part.iter().position(|&b| b == b' ') else {
        return Err((
            "badDate",
            "invalid author/committer line - bad date".to_string(),
        ));
    };
    let ts_bytes = &date_part[..space_pos];
    let tz_bytes = &date_part[space_pos + 1..];

    if ts_bytes.is_empty() || !ts_bytes.iter().all(|b| b.is_ascii_digit()) {
        return Err((
            "badDate",
            "invalid author/committer line - bad date".to_string(),
        ));
    }
    if ts_bytes.len() > 1 && ts_bytes[0] == b'0' {
        return Err((
            "zeroPaddedDate",
            "invalid author/committer line - zero-padded date".to_string(),
        ));
    }
    let Ok(ts_str) = std::str::from_utf8(ts_bytes) else {
        return Err((
            "badDate",
            "invalid author/committer line - bad date".to_string(),
        ));
    };
    if ts_str.parse::<i64>().is_err() {
        return Err((
            "badDateOverflow",
            "invalid author/committer line - date causes integer overflow".to_string(),
        ));
    }

    if tz_bytes.len() != 5
        || !matches!(tz_bytes[0], b'+' | b'-')
        || !tz_bytes[1..].iter().all(|b| b.is_ascii_digit())
    {
        return Err((
            "badTimezone",
            "invalid author/committer line - bad time zone".to_string(),
        ));
    }

    Ok(())
}

fn validate_strict_target_object(
    storage: &ClientStorage,
    target_oid: &ObjectHash,
    declared_type: ObjectType,
) -> CliResult<()> {
    match storage.get_object_type_streaming(target_oid, MAX_MKTAG_BYTES as u64) {
        Ok(actual_type) if actual_type == declared_type => Ok(()),
        Ok(actual_type) => Err(mktag_fatal(
            format!(
                "object '{target_oid}' tagged as '{declared_type}', but is a '{actual_type}' type"
            ),
            StableErrorCode::CliInvalidTarget,
        )),
        Err(GitError::ObjectNotFound(_)) => Err(mktag_fatal(
            format!("could not read tagged object '{target_oid}'"),
            StableErrorCode::CliInvalidTarget,
        )),
        Err(err) => Err(mktag_fatal(
            format!("failed to inspect tagged object '{target_oid}': {err}"),
            StableErrorCode::RepoCorrupt,
        )),
    }
}

#[cfg(test)]
mod tests {
    use git_internal::hash::{HashKind, set_hash_kind_for_test};

    use super::*;

    #[test]
    fn strict_and_no_strict_last_one_wins() {
        let def = MktagArgs::try_parse_from(["mktag"]).expect("default");
        assert!(def.is_strict());

        let no = MktagArgs::try_parse_from(["mktag", "--no-strict"]).expect("no-strict");
        assert!(!no.is_strict());

        let back_on =
            MktagArgs::try_parse_from(["mktag", "--no-strict", "--strict"]).expect("last wins");
        assert!(back_on.is_strict());

        let back_off =
            MktagArgs::try_parse_from(["mktag", "--strict", "--no-strict"]).expect("last wins");
        assert!(!back_off.is_strict());
    }

    #[test]
    fn tag_name_validation_matches_git_check_ref_format() {
        assert!(is_valid_tag_name_bytes(b"v1.0"));
        assert!(is_valid_tag_name_bytes(b"release/v1.0"));
        assert!(is_valid_tag_name_bytes(b"HEAD"));
        assert!(is_valid_tag_name_bytes(b"v\xff1"));

        assert!(!is_valid_tag_name_bytes(b""));
        assert!(!is_valid_tag_name_bytes(b"bad name"));
        assert!(!is_valid_tag_name_bytes(b"/leading"));
        assert!(!is_valid_tag_name_bytes(b"trailing/"));
        assert!(!is_valid_tag_name_bytes(b"a..b"));
        assert!(!is_valid_tag_name_bytes(b"a.lock"));
        assert!(!is_valid_tag_name_bytes(b"a@{b"));
        assert!(!is_valid_tag_name_bytes(b"a\rb"));
    }

    #[test]
    fn tagger_ident_validation_matches_git_fsck_ident() {
        assert!(validate_tagger_ident_bytes(b"Alice <a@b.c> 1700000000 +0000").is_ok());
        assert!(validate_tagger_ident_bytes(b" <a@b.c> 0 -0530").is_ok());
        assert!(validate_tagger_ident_bytes(b"Alice <> 100 +0060").is_ok());
        assert!(validate_tagger_ident_bytes(b"A\xff <a@b> 9223372036854775807 +0000").is_ok());

        assert!(validate_tagger_ident_bytes(b"bad").is_err());
        assert!(validate_tagger_ident_bytes(b"A<a@b> 100 +0000").is_err());
        assert!(validate_tagger_ident_bytes(b"A <a<b@c> 100 +0000").is_err());
        assert!(validate_tagger_ident_bytes(b"A <a@b> 01 +0000").is_err());
        assert!(validate_tagger_ident_bytes(b"A <a@b> -1 +0000").is_err());
        assert!(validate_tagger_ident_bytes(b"A <a@b> 18446744073709551615 +0000").is_err());
        assert!(validate_tagger_ident_bytes(b"A <a@b> 100 +0000 ").is_err());
        assert!(validate_tagger_ident_bytes(b"A <a@b> 100 0000").is_err());
    }

    #[test]
    fn bounded_stdin_rejects_oversized_payload() {
        let data = vec![b'a'; 17];
        let mut cursor = io::Cursor::new(data);
        let err = read_tag_input_bounded(&mut cursor, 16).expect_err("must reject > limit");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(err.exit_code(), 128);
    }

    #[test]
    #[serial_test::serial(hash_kind)]
    fn no_strict_allows_missing_object_type_mismatch_and_malformed_tagger() {
        let _kind = set_hash_kind_for_test(HashKind::Sha1);
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("objects dir");
        let storage = ClientStorage::init_local_existing(objects_dir);

        let missing_oid = "1111111111111111111111111111111111111111";
        let payload =
            format!("object {missing_oid}\ntype tree\ntag bad name\ntagger malformed\n\nbody\n");
        let mut warns = Vec::new();
        let err = run_mktag_bytes(
            payload.as_bytes(),
            true,
            &storage,
            HashKind::Sha1,
            true,
            &mut warns,
        )
        .expect_err("strict must reject malformed tagger and missing object");
        assert_eq!(err.exit_code(), 128);

        let mut warns2 = Vec::new();
        let oid = run_mktag_bytes(
            payload.as_bytes(),
            false,
            &storage,
            HashKind::Sha1,
            true,
            &mut warns2,
        )
        .expect("no-strict must store raw tag payload");
        let expected = ObjectHash::from_type_and_data_for_kind(
            HashKind::Sha1,
            ObjectType::Tag,
            payload.as_bytes(),
        )
        .unwrap();
        assert_eq!(oid, expected);
        let (stored, obj_type) = storage.get_typed(&oid).expect("stored tag");
        assert_eq!(obj_type, ObjectType::Tag);
        assert_eq!(stored, payload.as_bytes());
        assert!(!String::from_utf8_lossy(&warns2).is_empty());
    }
}
