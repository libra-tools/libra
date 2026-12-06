//! Extract commit metadata, message text, and patch text from one mail.
//!
//! The parser in this module is shared with `am` so subject cleanup, transfer
//! decoding, and message/patch splitting have one implementation.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use base64::Engine as _;
use chrono::DateTime;
use clap::Parser;
use serde::Serialize;

use crate::{
    command::apply::MAX_PATCH_BYTES,
    utils::{
        atomic_stream::StreamingAtomicFile,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data, stdout_write_error},
    },
};

pub const MAILINFO_EXAMPLES: &str = "\
EXAMPLES:
    libra mailinfo message patch < 0001-fix.patch
    libra mailinfo --quoted-cr=strip message patch < mail
    libra --quiet mailinfo message patch < mail
    libra --json mailinfo message patch < mail";

#[derive(Parser, Debug)]
#[command(after_help = MAILINFO_EXAMPLES)]
pub struct MailinfoArgs {
    /// Control handling of quoted carriage returns decoded from base64 or
    /// quoted-printable bodies (currently supports `strip`).
    #[arg(long = "quoted-cr", value_name = "ACTION")]
    pub quoted_cr: Option<String>,

    /// File that receives the decoded commit-message body.
    #[arg(value_name = "MSG")]
    pub message: PathBuf,

    /// File that receives the extracted patch, beginning at the `---` separator.
    #[arg(value_name = "PATCH")]
    pub patch: PathBuf,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum QuotedCrMode {
    /// Retain transfer-decoded CRLF unchanged (no strip, no extra warning).
    #[default]
    Default,
    /// Strip the trailing CR from CRLF line endings produced by base64 or
    /// quoted-printable transfer decoding, keeping LF and embedded CR intact.
    Strip,
}

pub(crate) fn parse_quoted_cr_cli(raw: Option<&str>) -> CliResult<Option<QuotedCrMode>> {
    match raw {
        None => Ok(None),
        Some("strip") => Ok(Some(QuotedCrMode::Strip)),
        Some(other) => Err(CliError::command_usage(format!(
            "unsupported --quoted-cr action '{other}' (only 'strip' is supported)"
        ))),
    }
}

pub(crate) fn parse_quoted_cr_config(raw: &str) -> CliResult<QuotedCrMode> {
    match raw.trim() {
        "strip" => Ok(QuotedCrMode::Strip),
        other => Err(CliError::command_usage(format!(
            "invalid or unsupported config value '{other}' for 'mailinfo.quotedCr' (only 'strip' is supported)"
        ))),
    }
}

/// Resolve the effective `quoted-cr` mode from an explicit CLI option or
/// cascaded `mailinfo.quotedCr` configuration (`local -> global -> system`
/// inside a repo; `global -> system` outside a repo).
pub(crate) async fn resolve_quoted_cr(
    cli_raw: Option<&str>,
    allow_local_repo: bool,
) -> CliResult<QuotedCrMode> {
    if let Some(mode) = parse_quoted_cr_cli(cli_raw)? {
        return Ok(mode);
    }
    let target = if allow_local_repo && crate::utils::util::try_get_storage_path(None).is_ok() {
        crate::internal::config::LocalIdentityTarget::CurrentRepo
    } else {
        crate::internal::config::LocalIdentityTarget::None
    };
    match crate::internal::config::read_cascaded_config_value_strict(target, "mailinfo.quotedCr")
        .await
    {
        Ok(Some(raw)) => parse_quoted_cr_config(&raw),
        Ok(None) => Ok(QuotedCrMode::Default),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read config 'mailinfo.quotedCr': {error}"
        ))),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedMail {
    pub(crate) author_name: String,
    pub(crate) author_email: String,
    pub(crate) date: String,
    pub(crate) author_date: String,
    pub(crate) subject: String,
    pub(crate) body_message: String,
    pub(crate) mailinfo_patch: String,
    pub(crate) apply_patch: String,
}

impl ParsedMail {
    pub(crate) fn author(&self) -> String {
        format!("{} <{}>", self.author_name, self.author_email)
    }

    pub(crate) fn commit_message(&self) -> String {
        if self.body_message.is_empty() {
            self.subject.clone()
        } else {
            format!("{}\n\n{}", self.subject, self.body_message)
        }
    }
}

#[derive(Debug, Serialize)]
struct MailinfoOutput<'a> {
    author: &'a str,
    email: &'a str,
    subject: &'a str,
    date: &'a str,
    message_path: String,
    patch_path: String,
    message_bytes: usize,
    patch_bytes: usize,
}

/// Parse one bounded UTF-8 mail from stdin and atomically replace both output
/// files after the complete mail has been validated.
///
/// # Side Effects
/// Replaces `MSG` and `PATCH` independently with same-directory atomic renames.
/// Reads `mailinfo.quotedCr` from cascaded config (`local -> global -> system`
/// when invoked inside a repository, or `global -> system` outside a repository)
/// before staging or writing either output file. No index, worktree, or object
/// storage is modified.
///
/// # Errors
/// Rejects invalid/unsupported `--quoted-cr` or `mailinfo.quotedCr`, oversized
/// or non-UTF-8 input, unsupported mail encodings, malformed metadata, unsafe
/// or aliased output destinations, and output I/O failures.
pub async fn execute_safe(args: MailinfoArgs, output: &OutputConfig) -> CliResult<()> {
    let quoted_cr = resolve_quoted_cr(args.quoted_cr.as_deref(), true).await?;
    let (message_identity, message_parent) = validate_output_path(&args.message, "message")?;
    let (patch_identity, patch_parent) = validate_output_path(&args.patch, "patch")?;
    if message_identity == patch_identity {
        return Err(CliError::command_usage(
            "mailinfo message and patch outputs must be different files",
        ));
    }

    let raw = read_mail_from_stdin()?;
    let parsed = parse_mail_bytes_with_options("stdin", &raw, quoted_cr)?;
    let message = if parsed.body_message.is_empty() {
        Vec::new()
    } else {
        format!("{}\n", parsed.body_message).into_bytes()
    };
    let patch = parsed.mailinfo_patch.as_bytes();

    // Stage both complete payloads before either destination moves, so read,
    // decode, allocation, and temporary-write failures preserve both outputs.
    // Each final replacement is atomic; two distinct filesystem paths cannot
    // be committed as one cross-file transaction.
    let message_staged = stage_output(
        "message",
        &args.message,
        &message_parent,
        message.as_slice(),
    )?;
    let patch_staged = stage_output("patch", &args.patch, &patch_parent, patch)?;
    message_staged
        .persist(&message_identity)
        .map_err(|error| output_write_error("message", &args.message, &message_parent, error))?;
    patch_staged
        .persist(&patch_identity)
        .map_err(|error| output_write_error("patch", &args.patch, &patch_parent, error))?;

    let result = MailinfoOutput {
        author: &parsed.author_name,
        email: &parsed.author_email,
        subject: &parsed.subject,
        date: &parsed.date,
        message_path: args.message.display().to_string(),
        patch_path: args.patch.display().to_string(),
        message_bytes: message.len(),
        patch_bytes: patch.len(),
    };
    if output.is_json() {
        return emit_json_data("mailinfo", &result, output);
    }
    if output.quiet {
        return Ok(());
    }

    let stdout = io::stdout();
    let mut writer = stdout.lock();
    writeln!(writer, "Author: {}", result.author)
        .and_then(|()| writeln!(writer, "Email: {}", result.email))
        .and_then(|()| writeln!(writer, "Subject: {}", result.subject))
        .and_then(|()| writeln!(writer, "Date: {}", result.date))
        .map_err(|error| stdout_write_error("write mailinfo metadata", error))
}

fn read_mail_from_stdin() -> CliResult<Vec<u8>> {
    let mut bytes = Vec::new();
    io::stdin()
        .take(MAX_PATCH_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            CliError::fatal(format!("failed to read mail from stdin: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if bytes.len() > MAX_PATCH_BYTES {
        return Err(CliError::fatal(format!(
            "mail input exceeds the {} MiB limit",
            MAX_PATCH_BYTES / (1024 * 1024)
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(bytes)
}

fn validate_output_path(path: &Path, label: &str) -> CliResult<(PathBuf, PathBuf)> {
    if path == Path::new("-") {
        return Err(CliError::command_usage(format!(
            "mailinfo {label} output cannot be '-'; provide a file path"
        )));
    }
    let file_name = path.file_name().ok_or_else(|| {
        CliError::command_usage(format!(
            "mailinfo {label} output '{}' has no file name",
            path.display()
        ))
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent).map_err(|error| {
        CliError::fatal(format!(
            "cannot access parent directory '{}' for mailinfo {label} output '{}': {error}",
            parent.display(),
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_hint("create the parent directory and make it writable, then retry")
    })?;
    if !canonical_parent.is_dir() {
        return Err(CliError::fatal(format!(
            "parent '{}' for mailinfo {label} output '{}' is not a directory",
            parent.display(),
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(CliError::fatal(format!(
                "mailinfo {label} output '{}' is a directory",
                path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CliError::fatal(format!(
                "cannot inspect mailinfo {label} output '{}': {error}",
                path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }
    Ok((canonical_parent.join(file_name), canonical_parent))
}

fn stage_output(
    label: &str,
    path: &Path,
    parent: &Path,
    bytes: &[u8],
) -> CliResult<StreamingAtomicFile> {
    let mut staged = StreamingAtomicFile::new_in(parent, false)
        .map_err(|error| output_write_error(label, path, parent, error))?;
    staged
        .write_all(bytes)
        .map_err(|error| output_write_error(label, path, parent, error))?;
    Ok(staged)
}

fn output_write_error(label: &str, path: &Path, parent: &Path, error: io::Error) -> CliError {
    CliError::fatal(format!(
        "failed to write mailinfo {label} output '{}': {error}",
        path.display()
    ))
    .with_stable_code(StableErrorCode::IoWriteFailed)
    .with_hint(format!(
        "ensure '{}' is writable and has enough free space",
        parent.display()
    ))
}

#[cfg(test)]
pub(crate) fn parse_mail(source: &str, raw: &str) -> CliResult<ParsedMail> {
    parse_mail_with_options(source, raw, QuotedCrMode::Default)
}

#[cfg(test)]
pub(crate) fn parse_mail_with_options(
    source: &str,
    raw: &str,
    quoted_cr: QuotedCrMode,
) -> CliResult<ParsedMail> {
    parse_mail_bytes_with_options(source, raw.as_bytes(), quoted_cr)
}

/// Classification of a `mailinfo` failure for `am` session lifecycle handling
/// (`SAA-02` / `t4254#3/#4`): NUL-byte rejections on a structurally valid mail
/// must pause inside an active `am` session so follow-up `am --abort` exits 0,
/// while malformed/non-UTF-8 non-mail inputs fail before claiming a session.
pub(crate) enum AmMailParseError {
    StartupReject(CliError),
    SessionPause { detail: String },
}

pub(crate) fn parse_mail_bytes_with_options(
    source: &str,
    raw: &[u8],
    quoted_cr: QuotedCrMode,
) -> CliResult<ParsedMail> {
    match parse_mail_bytes_for_am(source, raw, quoted_cr) {
        Ok(parsed) => Ok(parsed),
        Err(AmMailParseError::StartupReject(err)) => Err(err),
        Err(AmMailParseError::SessionPause { detail }) => Err(invalid_mail(source, &detail)),
    }
}

pub(crate) fn parse_mail_bytes_for_am(
    source: &str,
    raw: &[u8],
    quoted_cr: QuotedCrMode,
) -> Result<ParsedMail, AmMailParseError> {
    let invalid_utf8 = || {
        let msg = if source == "stdin" {
            "mail input from stdin is not valid UTF-8".to_string()
        } else {
            format!("mail patch '{source}' is not valid UTF-8")
        };
        AmMailParseError::StartupReject(
            CliError::fatal(msg).with_stable_code(StableErrorCode::CliInvalidArguments),
        )
    };
    let (raw_headers_bytes, raw_body_bytes) =
        split_envelope_and_headers_bytes(raw).ok_or_else(|| {
            if std::str::from_utf8(raw).is_err() {
                invalid_utf8()
            } else {
                AmMailParseError::StartupReject(invalid_mail(
                    source,
                    "missing blank line after mail headers",
                ))
            }
        })?;
    let headers_text = decode_headers_bytes(raw_headers_bytes).map_err(|err| match err {
        HeaderBytesError::InvalidUtf8 => invalid_utf8(),
        HeaderBytesError::Detail(detail) => {
            AmMailParseError::StartupReject(invalid_mail(source, &detail))
        }
    })?;
    let headers = parse_headers(&headers_text)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
    let content_type = header(&headers, "content-type").unwrap_or("text/plain");
    let transfer = header(&headers, "content-transfer-encoding").unwrap_or("8bit");
    let body = extract_text_body_bytes(content_type, transfer, raw_body_bytes, 0, quoted_cr)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
    if body.contains('\0') {
        return Err(AmMailParseError::SessionPause {
            detail: "a NUL byte in commit log message not allowed".to_string(),
        });
    }

    let raw_from =
        required_header(&headers, "from", source).map_err(AmMailParseError::StartupReject)?;
    let author = decode_encoded_words(raw_from)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
    let date = required_header(&headers, "date", source)
        .map_err(AmMailParseError::StartupReject)?
        .trim()
        .to_string();
    validate_decoded_header_for_am(source, "Date", &date)?;
    let author_date = normalize_author_date(&date)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
    let raw_subject =
        required_header(&headers, "subject", source).map_err(AmMailParseError::StartupReject)?;
    let subject = decode_encoded_words(raw_subject)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
    validate_decoded_header_for_am(source, "Subject", &subject)?;
    let subject = clean_patch_subject(&subject);
    if subject.is_empty() {
        return Err(AmMailParseError::StartupReject(invalid_mail(
            source,
            "patch subject is empty",
        )));
    }

    // Split on LF only (never `str::lines()`, which silently strips `\r` before
    // `\n`) so transfer-decoded CRLF sequences are preserved intact when
    // `QuotedCrMode::Default` is active (AM-11).
    let body_trimmed_final_lf = body.strip_suffix('\n').unwrap_or(&body);
    let lines: Vec<&str> = if body.is_empty() {
        Vec::new()
    } else {
        body_trimmed_final_lf.split('\n').collect()
    };
    let diff_start = lines
        .iter()
        .position(|line| line.starts_with("diff --git "))
        .ok_or_else(|| {
            AmMailParseError::StartupReject(invalid_mail(
                source,
                "mail body contains no 'diff --git' patch",
            ))
        })?;
    let separator = lines[..diff_start]
        .iter()
        .rposition(|line| line.strip_suffix('\r').unwrap_or(line) == "---")
        .ok_or_else(|| {
            AmMailParseError::StartupReject(invalid_mail(
                source,
                "mail patch is missing the '---' separator",
            ))
        })?;
    let mut message_start = lines[..separator]
        .iter()
        .position(|line| !line.strip_suffix('\r').unwrap_or(line).is_empty())
        .unwrap_or(separator);
    let author = if let Some(in_body_from) = lines
        .get(message_start)
        .and_then(|line| line.strip_prefix("From: "))
    {
        let decoded = decode_encoded_words(in_body_from.trim())
            .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
        message_start += 1;
        if lines
            .get(message_start)
            .is_some_and(|line| line.strip_suffix('\r').unwrap_or(line).is_empty())
        {
            message_start += 1;
        }
        decoded
    } else {
        author
    };
    validate_decoded_header_for_am(source, "From", &author)?;
    let (author_name, author_email) = split_author(&author)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))?;
    let mut message_end = separator;
    while message_end > message_start
        && lines[message_end - 1]
            .strip_suffix('\r')
            .unwrap_or(lines[message_end - 1])
            .is_empty()
    {
        message_end -= 1;
    }
    let body_message = lines[message_start..message_end].join("\n");

    let mailinfo_patch = format!("{}\n", lines[separator..].join("\n"));
    let mut apply_patch = format!("{}\n", lines[diff_start..].join("\n"));
    if let Some(signature) = apply_patch
        .find("\n-- \n")
        .or_else(|| apply_patch.find("\n-- \r\n"))
    {
        apply_patch.truncate(signature + 1);
    }
    Ok(ParsedMail {
        author_name,
        author_email,
        date,
        author_date,
        subject,
        body_message,
        mailinfo_patch,
        apply_patch,
    })
}

fn validate_decoded_header_for_am(
    source: &str,
    name: &str,
    value: &str,
) -> Result<(), AmMailParseError> {
    if value.contains('\0') {
        return Err(AmMailParseError::SessionPause {
            detail: format!("a NUL byte in '{name}' is not allowed"),
        });
    }
    validate_decoded_header(name, value)
        .map_err(|detail| AmMailParseError::StartupReject(invalid_mail(source, &detail)))
}

enum HeaderBytesError {
    InvalidUtf8,
    Detail(String),
}

/// Normalize CRLF and standalone CR bytes to LF for ASCII-superset streams.
fn normalize_line_endings_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut idx = 0usize;
    while idx < input.len() {
        match input[idx] {
            b'\r' => {
                out.push(b'\n');
                if input.get(idx + 1) == Some(&b'\n') {
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            byte => {
                out.push(byte);
                idx += 1;
            }
        }
    }
    out
}

/// Split an optional mbox `From ` envelope line and locate the first blank line
/// separating headers from raw body bytes without requiring body bytes to be UTF-8.
fn split_envelope_and_headers_bytes(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = if raw.starts_with(b"From ") {
        let (_, after_first) = split_next_line_bytes(raw)?;
        after_first
    } else {
        raw
    };
    split_part_header_and_body_bytes(rest)
}

/// Split one line (stripped of its trailing `\r\n`, `\n`, or `\r`) and the
/// remaining bytes after its line terminator. Returns `None` if no line
/// terminator exists in `input`.
fn split_next_line_bytes(input: &[u8]) -> Option<(&[u8], &[u8])> {
    for (idx, &byte) in input.iter().enumerate() {
        if byte == b'\n' {
            return Some((&input[..idx], &input[idx + 1..]));
        }
        if byte == b'\r' {
            let next = if input.get(idx + 1) == Some(&b'\n') {
                idx + 2
            } else {
                idx + 1
            };
            return Some((&input[..idx], &input[next..]));
        }
    }
    None
}

/// Locate the blank line separating a header block from its body in raw bytes.
fn split_part_header_and_body_bytes(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut offset = 0usize;
    while offset < input.len() {
        let (line, after) = split_next_line_bytes(&input[offset..])?;
        if line.is_empty() {
            return Some((&input[..offset], after));
        }
        offset = input.len() - after.len();
    }
    None
}

/// Decode a raw mail header block into UTF-8. ASCII/UTF-8 headers pass straight
/// through; if raw 8-bit non-UTF-8 header bytes appear alongside an explicit
/// supported non-UTF-8 `Content-Type` charset, transcode them with that charset.
fn decode_headers_bytes(raw_headers: &[u8]) -> Result<String, HeaderBytesError> {
    let normalized = normalize_line_endings_bytes(raw_headers);
    if let Ok(text) = String::from_utf8(normalized.clone()) {
        return Ok(text);
    }
    // Probe ASCII `Content-Type` header for an explicit non-UTF-8 charset.
    let lossy = String::from_utf8_lossy(&normalized);
    if let Ok(probed_headers) = parse_headers(&lossy)
        && let Some(content_type) = header(&probed_headers, "content-type")
        && let Some(charset) = content_type_parameter(content_type, "charset")
    {
        let trimmed = charset.trim().trim_matches('"');
        if !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("utf-8")
            && !trimmed.eq_ignore_ascii_case("utf8")
            && is_supported_charset(trimmed)
        {
            return charset_bytes_to_utf8(normalized, trimmed).map_err(HeaderBytesError::Detail);
        }
    }
    Err(HeaderBytesError::InvalidUtf8)
}

fn parse_headers(raw: &str) -> Result<Vec<(String, String)>, String> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in raw.lines() {
        if line.starts_with([' ', '\t']) {
            let (_, value) = headers
                .last_mut()
                .ok_or_else(|| "mail header continuation has no preceding header".to_string())?;
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("malformed mail header '{line}'"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!("invalid mail header name '{name}'"));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    Ok(headers)
}

/// Cap on multipart nesting (PD-09 ④): real mails nest one or two
/// levels; a hostile boundary bomb must not recurse unbounded.
const MAX_MULTIPART_DEPTH: usize = 4;

/// PD-09 ④: produce the mail's effective TEXT body. `text/plain`
/// decodes directly (the historical behavior, byte-identical);
/// `multipart/*` containers split on their boundary and concatenate
/// every supported text part in order — `text/plain`, `text/x-patch`,
/// and `text/x-diff` (the attachment types `format-patch --attach`
/// produces) — recursing into nested multiparts (bounded) and skipping
/// non-text parts such as HTML alternatives or binary attachments.
fn extract_text_body_bytes(
    content_type: &str,
    transfer: &str,
    encoded: &[u8],
    depth: usize,
    quoted_cr: QuotedCrMode,
) -> Result<String, String> {
    if depth > MAX_MULTIPART_DEPTH {
        return Err("multipart mail nests too deep".to_string());
    }
    let media = media_type_of(content_type);
    if !media.starts_with("multipart/") {
        validate_content_type(content_type)?;
        let charset = text_charset(content_type);
        return decode_transfer_bytes_and_charset(encoded, transfer, &charset, quoted_cr);
    }
    // RFC 2045: a multipart container itself must use an identity
    // transfer encoding.
    match transfer.trim().to_ascii_lowercase().as_str() {
        "" | "7bit" | "8bit" | "binary" => {}
        other => {
            return Err(format!(
                "unsupported Content-Transfer-Encoding '{other}' on a multipart container"
            ));
        }
    }
    let boundary = content_type_parameter(content_type, "boundary")
        .ok_or_else(|| "multipart mail is missing its boundary parameter".to_string())?;
    if boundary.is_empty() {
        return Err("multipart mail has an empty boundary parameter".to_string());
    }
    let mut collected = String::new();
    for part in split_multipart_bytes(encoded, &boundary)? {
        // RFC 2046: a part may have an EMPTY header section — its content
        // starts right after a leading blank line. Detect that before the
        // generic headers/body split so a body paragraph break is never
        // mis-read as the header separator.
        let (raw_part_headers, part_body) = if let Some(body) = part.strip_prefix(b"\n") {
            (&[][..], body)
        } else if let Some(body) = part.strip_prefix(b"\r\n") {
            (&[][..], body)
        } else {
            match split_part_header_and_body_bytes(&part) {
                Some((headers, body)) => (headers, body),
                // A headerless part is implicit text/plain.
                None => (&[][..], part.as_slice()),
            }
        };
        let part_headers_text =
            decode_headers_bytes(raw_part_headers).map_err(|err| match err {
                HeaderBytesError::InvalidUtf8 => {
                    "multipart part headers are not valid UTF-8".to_string()
                }
                HeaderBytesError::Detail(detail) => detail,
            })?;
        let part_headers = parse_headers(&part_headers_text)?;
        let part_type = header(&part_headers, "content-type").unwrap_or("text/plain");
        let part_transfer = header(&part_headers, "content-transfer-encoding").unwrap_or("8bit");
        let part_media = media_type_of(part_type);
        if part_media.starts_with("multipart/") {
            let nested =
                extract_text_body_bytes(part_type, part_transfer, part_body, depth + 1, quoted_cr)?;
            push_text_part(&mut collected, &nested);
            continue;
        }
        if !matches!(
            part_media.as_str(),
            "text/plain" | "text/x-patch" | "text/x-diff"
        ) {
            // HTML alternatives, binary attachments, signatures … are not
            // patch carriers; skipping them mirrors `git mailinfo`.
            continue;
        }
        validate_text_charset(part_type)?;
        let charset = text_charset(part_type);
        let decoded =
            decode_transfer_bytes_and_charset(part_body, part_transfer, &charset, quoted_cr)?;
        push_text_part(&mut collected, &decoded);
    }
    if collected.trim().is_empty() {
        return Err("multipart mail carries no supported text part".to_string());
    }
    Ok(collected)
}

/// Join text parts with a separating newline so a body part that does
/// not end in one cannot glue onto the next part's first line.
fn push_text_part(collected: &mut String, part: &str) {
    if !collected.is_empty() && !collected.ends_with('\n') {
        collected.push('\n');
    }
    collected.push_str(part);
}

/// Split a Content-Type header's `;`-separated parameters WITHOUT
/// breaking inside quoted values (`name="a;b"`), per RFC 2045 §5.1.
fn split_ct_params(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    for (index, byte) in value.bytes().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b';' if !in_quotes => {
                parts.push(&value[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

fn media_type_of(content_type: &str) -> String {
    split_ct_params(content_type)
        .first()
        .copied()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Extract a `name=value` parameter from a Content-Type header,
/// stripping optional quotes.
fn content_type_parameter(value: &str, name: &str) -> Option<String> {
    for parameter in split_ct_params(value).into_iter().skip(1) {
        let Some((candidate, parameter_value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if candidate.trim().eq_ignore_ascii_case(name) {
            return Some(parameter_value.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// Split a raw-byte multipart body on its boundary lines. The preamble (before
/// the first boundary) is discarded; the closing `--boundary--` ends the
/// scan; an unterminated final part is tolerated (matching mail
/// tooling). Each part's trailing delimiter newline is removed.
fn split_multipart_bytes(body: &[u8], boundary: &str) -> Result<Vec<Vec<u8>>, String> {
    let open = format!("--{boundary}");
    let close = format!("--{boundary}--");
    let open_bytes = open.as_bytes();
    let close_bytes = close.as_bytes();
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    for line in body.split_inclusive(|&b| b == b'\n') {
        // RFC 2046 §5.1.1: a boundary delimiter line may carry trailing
        // transport padding (spaces/tabs) before the CRLF.
        let mut bare = line;
        while let Some(&last) = bare.last() {
            if matches!(last, b'\n' | b'\r') {
                bare = &bare[..bare.len() - 1];
            } else {
                break;
            }
        }
        while let Some(&last) = bare.last() {
            if matches!(last, b' ' | b'\t') {
                bare = &bare[..bare.len() - 1];
            } else {
                break;
            }
        }
        if bare == close_bytes {
            if let Some(part) = current.take() {
                parts.push(trim_part_delimiter_newline_bytes(part));
            }
            break;
        }
        if bare == open_bytes {
            if let Some(part) = current.take() {
                parts.push(trim_part_delimiter_newline_bytes(part));
            }
            current = Some(Vec::new());
            continue;
        }
        if let Some(part) = current.as_mut() {
            part.extend_from_slice(line);
        }
    }
    if let Some(part) = current.take() {
        parts.push(trim_part_delimiter_newline_bytes(part));
    }
    if parts.is_empty() {
        return Err("multipart mail has no parts for its declared boundary".to_string());
    }
    Ok(parts)
}

/// The newline immediately before a boundary belongs to the delimiter,
/// not to the part content (RFC 2046 §5.1.1).
fn trim_part_delimiter_newline_bytes(mut part: Vec<u8>) -> Vec<u8> {
    if part.last() == Some(&b'\n') {
        part.pop();
        if part.last() == Some(&b'\r') {
            part.pop();
        }
    }
    part
}

fn validate_content_type(value: &str) -> Result<(), String> {
    let binding = media_type_of(value);
    let media_type = binding.as_str();
    if !media_type.eq_ignore_ascii_case("text/plain") {
        return Err(format!(
            "unsupported Content-Type '{media_type}'; expected text/plain or a multipart container"
        ));
    }
    validate_text_charset(value)
}

fn validate_text_charset(value: &str) -> Result<(), String> {
    for parameter in split_ct_params(value).into_iter().skip(1) {
        let Some((name, parameter_value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") {
            let charset = parameter_value.trim().trim_matches('"');
            if !is_supported_charset(charset) {
                return Err(format!("unsupported text charset '{charset}'"));
            }
        }
    }
    Ok(())
}

fn validate_decoded_header(name: &str, value: &str) -> Result<(), String> {
    if value.contains('\0') {
        return Err(format!("a NUL byte in '{name}' is not allowed"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "decoded {name} header contains a control character"
        ));
    }
    Ok(())
}

/// Charset parameter for a single-part Content-Type (UTF-8 when absent).
fn text_charset(content_type: &str) -> String {
    content_type_parameter(content_type, "charset")
        .map(|charset| charset.trim().trim_matches('"').to_string())
        .filter(|charset| !charset.is_empty())
        .unwrap_or_else(|| "utf-8".to_string())
}

fn split_author(author: &str) -> Result<(String, String), String> {
    validate_decoded_header("From", author)?;
    let author = author.trim();
    let Some(start) = author.find('<') else {
        return Err("From header must use 'Name <email>' format".to_string());
    };
    let Some(relative_end) = author[start..].find('>') else {
        return Err("From header must use 'Name <email>' format".to_string());
    };
    let end = start + relative_end;
    let name = author[..start].trim();
    let email = author[start + 1..end].trim();
    if name.is_empty()
        || email.is_empty()
        || end != author.len() - 1
        || name.contains(['<', '>'])
        || email.contains(['<', '>'])
    {
        return Err("From header must use 'Name <email>' format".to_string());
    }
    Ok((name.to_string(), email.to_string()))
}

pub(crate) fn validate_author(author: &str) -> Result<(), String> {
    split_author(author).map(|_| ())
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value.as_str())
}

fn required_header<'a>(
    headers: &'a [(String, String)],
    name: &str,
    source: &str,
) -> CliResult<&'a str> {
    header(headers, name)
        .ok_or_else(|| invalid_mail(source, &format!("missing required {name} header")))
}

/// Resolve a WHATWG/ICONV charset label via `encoding_rs`, rejecting the
/// synthetic `replacement` pseudo-encoding so unrecognized/forbidden labels
/// remain fail-closed.
fn resolve_encoding(charset: &str) -> Option<&'static encoding_rs::Encoding> {
    let encoding = encoding_rs::Encoding::for_label(charset.trim().as_bytes())?;
    if encoding == encoding_rs::REPLACEMENT {
        return None;
    }
    Some(encoding)
}

fn is_utf16_charset(charset: &str) -> bool {
    matches!(
        charset.trim().to_ascii_lowercase().as_str(),
        "utf-16" | "utf-16le" | "utf-16be"
    )
}

/// True for the charsets `mailinfo`/`am` can decode to UTF-8.
fn is_supported_charset(charset: &str) -> bool {
    let trimmed = charset.trim();
    if trimmed.is_empty() {
        return false;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" | "us-ascii" | "ascii" | "iso-8859-1" | "latin1" | "latin-1" => true,
        _ => resolve_encoding(trimmed).is_some(),
    }
}

/// Strip only the trailing CR from CRLF line endings produced by transfer
/// decoding (`base64` / `quoted-printable`), keeping LF intact and preserving
/// embedded standalone CRs and any unpaired CR at EOF (Git
/// `mailinfo.c:1004-1017,1087-1112`).
fn strip_quoted_cr_line_endings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        if let Some(without_crlf) = segment.strip_suffix("\r\n") {
            out.push_str(without_crlf);
            out.push('\n');
        } else {
            out.push_str(segment);
        }
    }
    out
}

/// Decode raw transfer-encoded bytes and transcode `charset` to UTF-8.
/// When `quoted_cr` is [`QuotedCrMode::Strip`] and `encoding` is `base64` or
/// `quoted-printable`, strips line-ending CRLF CRs after decoding.
fn decode_transfer_bytes_and_charset(
    body: &[u8],
    encoding: &str,
    charset: &str,
    quoted_cr: QuotedCrMode,
) -> Result<String, String> {
    let normalized_encoding = encoding.trim().to_ascii_lowercase();
    let decoded = match normalized_encoding.as_str() {
        "" | "7bit" | "8bit" | "binary" => {
            if is_utf16_charset(charset) {
                charset_bytes_to_utf8(body.to_vec(), charset)?
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
            } else {
                let normalized = normalize_line_endings_bytes(body);
                charset_bytes_to_utf8(normalized, charset)?
            }
        }
        "base64" => {
            let text = std::str::from_utf8(body)
                .map_err(|_| "invalid base64 mail body: non-UTF-8 bytes".to_string())?;
            let compact: String = text
                .chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(compact)
                .map_err(|error| format!("invalid base64 mail body: {error}"))?;
            charset_bytes_to_utf8(bytes, charset)?
        }
        "quoted-printable" => {
            let normalized = normalize_line_endings_bytes(body);
            let bytes = decode_quoted_printable_bytes(&normalized)?;
            charset_bytes_to_utf8(bytes, charset)?
        }
        other => return Err(format!("unsupported Content-Transfer-Encoding '{other}'")),
    };
    if quoted_cr == QuotedCrMode::Strip
        && matches!(normalized_encoding.as_str(), "base64" | "quoted-printable")
    {
        Ok(strip_quoted_cr_line_endings(&decoded))
    } else {
        Ok(decoded)
    }
}

/// Transcode a single-part byte sequence from `charset` to UTF-8.
/// Keeps strict `utf-8`/`us-ascii` validation and exact ISO-8859-1 byte-to-Unicode
/// mapping (`U+0000..=U+00FF`), while resolving general ICONV/WHATWG charsets
/// (`Shift_JIS`, `GB18030`, `windows-1252`, `EUC-JP`, `EUC-KR`, `KOI8-R`,
/// `ISO-8859-2..16`, `UTF-16*`, etc.) via `encoding_rs`.
fn charset_bytes_to_utf8(bytes: Vec<u8>, charset: &str) -> Result<String, String> {
    let trimmed = charset.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" => {
            String::from_utf8(bytes).map_err(|_| "decoded mail body is not UTF-8".to_string())
        }
        "us-ascii" | "ascii" => {
            if bytes.iter().all(u8::is_ascii) {
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            } else {
                Err("decoded us-ascii mail body contains non-ASCII bytes".to_string())
            }
        }
        "iso-8859-1" | "latin1" | "latin-1" => Ok(bytes.into_iter().map(char::from).collect()),
        _ => {
            let encoding = resolve_encoding(trimmed)
                .ok_or_else(|| format!("unsupported text charset '{trimmed}'"))?;
            let (decoded, had_errors) = encoding.decode_with_bom_removal(&bytes);
            if had_errors {
                return Err(format!("decoded mail content is not valid '{trimmed}'"));
            }
            Ok(decoded.into_owned())
        }
    }
}

fn decode_quoted_printable(input: &str) -> Result<Vec<u8>, String> {
    decode_quoted_printable_bytes(input.as_bytes())
}

fn decode_quoted_printable_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'=' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        if bytes.get(index + 1) == Some(&b'\n') {
            index += 2;
            continue;
        }
        let high = bytes
            .get(index + 1)
            .and_then(|byte| hex_value(*byte))
            .ok_or_else(|| "invalid quoted-printable escape".to_string())?;
        let low = bytes
            .get(index + 2)
            .and_then(|byte| hex_value(*byte))
            .ok_or_else(|| "invalid quoted-printable escape".to_string())?;
        decoded.push((high << 4) | low);
        index += 3;
    }
    Ok(decoded)
}

fn decode_encoded_words(input: &str) -> Result<String, String> {
    let mut output = String::new();
    let mut rest = input;
    let mut previous_was_encoded = false;
    while let Some(start) = rest.find("=?") {
        let prefix = &rest[..start];
        if !previous_was_encoded || !prefix.chars().all(char::is_whitespace) {
            output.push_str(prefix);
        }
        let word = &rest[start + 2..];
        let (charset, after_charset) = word
            .split_once('?')
            .ok_or_else(|| "malformed RFC 2047 encoded word".to_string())?;
        let (encoding, after_encoding) = after_charset
            .split_once('?')
            .ok_or_else(|| "malformed RFC 2047 encoded word".to_string())?;
        let (encoded, after_word) = after_encoding
            .split_once("?=")
            .ok_or_else(|| "malformed RFC 2047 encoded word".to_string())?;
        if !is_supported_charset(charset) {
            return Err(format!("unsupported RFC 2047 charset '{charset}'"));
        }
        let bytes = match encoding.to_ascii_lowercase().as_str() {
            "b" => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|error| format!("invalid RFC 2047 base64 word: {error}"))?,
            "q" => decode_quoted_printable(&encoded.replace('_', " "))?,
            other => return Err(format!("unsupported RFC 2047 encoding '{other}'")),
        };
        let decoded = charset_bytes_to_utf8(bytes, charset)?;
        output.push_str(&decoded);
        rest = after_word;
        previous_was_encoded = true;
    }
    output.push_str(rest);
    Ok(output)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn clean_patch_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    if let Some(close) = trimmed.find(']')
        && trimmed.starts_with('[')
        && matches!(
            trimmed[1..close]
                .trim()
                .split_ascii_whitespace()
                .next(),
            Some(marker) if marker.eq_ignore_ascii_case("patch")
        )
    {
        return trimmed[close + 1..].trim().to_string();
    }
    trimmed.to_string()
}

fn normalize_author_date(value: &str) -> Result<String, String> {
    let date = DateTime::parse_from_rfc2822(value)
        .map_err(|error| format!("invalid Date header '{value}': {error}"))?;
    let seconds = date.offset().local_minus_utc();
    let sign = if seconds < 0 { '-' } else { '+' };
    let absolute = seconds.unsigned_abs();
    Ok(format!(
        "{} {sign}{:02}{:02}",
        date.timestamp(),
        absolute / 3600,
        (absolute % 3600) / 60
    ))
}

pub(crate) fn invalid_mail(source: &str, detail: &str) -> CliError {
    CliError::fatal(format!("invalid mail patch '{source}': {detail}"))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &str = "From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH 1/1] fix greeting\n\
Content-Type: text/plain; charset=UTF-8\n\
Content-Transfer-Encoding: 8bit\n\
\n\
Explain why.\n\
---\n\
\x20file.txt | 2 +-\n\
\x201 file changed, 1 insertion(+), 1 deletion(-)\n\
\n\
diff --git a/file.txt b/file.txt\n\
--- a/file.txt\n\
+++ b/file.txt\n\
@@ -1 +1 @@\n\
-old\n\
+new\n\
-- \n\
libra 0.18.84\n";

    #[test]
    fn parses_plain_format_patch_mail_for_mailinfo_and_am() {
        let parsed = parse_mail("one.patch", MAIL).expect("parse mail");
        assert_eq!(parsed.author(), "Alice Example <alice@example.com>");
        assert_eq!(parsed.subject, "fix greeting");
        assert_eq!(parsed.body_message, "Explain why.");
        assert_eq!(parsed.commit_message(), "fix greeting\n\nExplain why.");
        assert!(parsed.mailinfo_patch.starts_with("---\n file.txt"));
        assert!(parsed.mailinfo_patch.contains("libra 0.18.84"));
        assert!(!parsed.apply_patch.contains("libra 0.18.84"));
    }

    #[test]
    fn decodes_quoted_printable_and_encoded_subject() {
        assert_eq!(
            decode_quoted_printable("hello=20world=0A").expect("decode"),
            b"hello world\n".to_vec()
        );
        assert_eq!(
            decode_encoded_words("=?UTF-8?Q?fix=3A_caf=C3=A9?=").expect("decode"),
            "fix: café"
        );
        assert_eq!(
            decode_encoded_words("=?UTF-8?Q?fix=3A?= =?UTF-8?Q?_caf=C3=A9?=")
                .expect("decode adjacent words"),
            "fix: café"
        );
    }

    #[test]
    fn cleans_only_patch_subject_prefix() {
        assert_eq!(clean_patch_subject("[PATCH v2 2/3] topic"), "topic");
        assert_eq!(clean_patch_subject("[RFC] topic"), "[RFC] topic");
        assert_eq!(clean_patch_subject("[dispatch] topic"), "[dispatch] topic");
    }

    #[test]
    fn rejects_unsupported_content_types_and_header_injection() {
        assert!(validate_content_type("text/plain; charset=UTF-8").is_ok());
        assert!(validate_content_type("text/plain; charset=iso-8859-1").is_ok());
        assert!(validate_content_type("text/plain; charset=shift_jis").is_ok());
        assert!(validate_content_type("text/plain; charset=GB18030").is_ok());
        assert!(validate_content_type("text/plain; charset=windows-1252").is_ok());
        assert!(validate_content_type("multipart/mixed; boundary=x").is_err());
        assert!(validate_content_type("text/plain; charset=x-unknown-charset").is_err());

        // Shift_JIS (あ = 0x82 0xA0) and GB18030 (中 = 0xD6 0xD0) transcode cleanly.
        assert_eq!(
            charset_bytes_to_utf8(vec![0x82, 0xA0], "Shift_JIS").expect("decode sjis"),
            "あ"
        );
        assert_eq!(
            charset_bytes_to_utf8(vec![0xD6, 0xD0], "GB18030").expect("decode gb18030"),
            "中"
        );
        // ISO-8859-1 keeps strict 1:1 byte-to-Unicode mapping (0x80 -> U+0080, not €).
        assert_eq!(
            charset_bytes_to_utf8(vec![0x80, 0xE9], "ISO-8859-1").expect("decode latin1"),
            "\u{0080}é"
        );
        // windows-1252 maps 0x80 -> €.
        assert_eq!(
            charset_bytes_to_utf8(vec![0x80], "windows-1252").expect("decode win1252"),
            "€"
        );

        let decoded = decode_encoded_words("=?UTF-8?B?QWxpY2UK?= <alice@example.com>")
            .expect("decode injected header");
        assert!(split_author(&decoded).is_err());
        assert!(split_author("Alice Example <alice@example.com>").is_ok());
        assert!(split_author("Alice <alias <alice@example.com>").is_err());
    }
}
