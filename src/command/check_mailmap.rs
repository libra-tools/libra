//! `libra check-mailmap` — resolve `Name <email>` contacts through repository
//! mailmap sources (`.mailmap`, `mailmap.blob`, and `mailmap.file`), a focused
//! subset of `git check-mailmap`.
//!
//! Shares the repository mailmap loader with `cat-file --use-mailmap`; wiring
//! the same resolver into `log` / `blame` author display is a documented
//! follow-up.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{errors::GitError, internal::object::types::ObjectType};
use serde::Serialize;

use crate::utils::{
    client_storage::ClientStorage,
    error::{CliError, CliResult, StableErrorCode},
    output::{OutputConfig, emit_json_data},
    path, util,
};

/// Maximum mailmap file/blob size accepted (4 MiB) to bound memory on
/// adversarial or oversized files.
const MAX_MAILMAP_BYTES: u64 = 4 * 1024 * 1024;

pub const CHECK_MAILMAP_EXAMPLES: &str = "\
EXAMPLES:
    libra check-mailmap 'Bob <bob@old.example>'    Resolve one contact via .mailmap
    printf 'Bob <bob@old.example>\\n' | libra check-mailmap --stdin
    libra --json check-mailmap 'Bob <bob@x>'       Structured { contacts: [...] }";

/// Resolve `Name <email>` or bare email contacts through `.mailmap`.
#[derive(Parser, Debug)]
#[command(after_help = CHECK_MAILMAP_EXAMPLES)]
pub struct CheckMailmapArgs {
    /// Read contacts (one per line, `Name <email>` or bare email) from stdin,
    /// after any positional contacts.
    #[clap(long)]
    pub stdin: bool,

    /// Contacts to resolve (`Name <email>` or bare email).
    #[clap(value_name = "CONTACT")]
    pub contacts: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CheckMailmapOutput {
    contacts: Vec<String>,
}

/// One parsed `.mailmap` entry. `old_*` is the key to match; `new_*` is what to
/// emit (an empty `new_name` keeps the looked-up name).
#[derive(Debug)]
pub(crate) struct MailmapEntry {
    new_name: String,
    new_email: String,
    old_name: Option<String>,
    old_email: String,
}

pub async fn execute(args: CheckMailmapArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: CheckMailmapArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let usage = |message: String| {
        CliError::command_usage(message)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    };

    let storage = ClientStorage::try_init(path::objects())?;
    let workdir = util::try_working_dir().unwrap_or_else(|_| {
        storage
            .base_path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    });
    let mailmap = load_mailmap_for_repo(&workdir, &storage).await?;

    let mut inputs = args.contacts.clone();
    if args.stdin {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|error| {
                CliError::fatal(format!("failed to read contacts from stdin: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        inputs.extend(
            buffer
                .split_inclusive('\n')
                .map(|line| line.strip_suffix('\n').unwrap_or(line).to_string()),
        );
    } else if inputs.is_empty() {
        return Err(usage("no contacts specified".to_string()));
    }

    let mut resolved = Vec::with_capacity(inputs.len());
    for input in &inputs {
        let (name, email) = parse_contact(input);
        let (out_name, out_email) = resolve(&mailmap, &name, &email);
        resolved.push(format_contact(&out_name, &out_email));
    }

    if output.is_json() {
        emit_json_data(
            "check-mailmap",
            &CheckMailmapOutput { contacts: resolved },
            output,
        )
    } else {
        for contact in &resolved {
            println!("{contact}");
        }
        Ok(())
    }
}

/// Crate-wide synchronous mailmap loader (used by `shortlog`).
pub(crate) fn load_mailmap_from(workdir: &Path) -> CliResult<Vec<MailmapEntry>> {
    let mut entries = Vec::new();
    append_mailmap_file(&mut entries, &workdir.join(".mailmap"))?;
    if let Some(configured) = util::optional_cascaded_config_path("mailmap.file", workdir) {
        append_mailmap_file(&mut entries, &configured)?;
    }
    Ok(entries)
}

/// Load and parse mailmap sources for a repository in Git precedence order:
/// worktree `.mailmap` (when not bare and present), `mailmap.blob` (defaulting
/// to `HEAD:.mailmap` in bare repos when unset), and `mailmap.file` (whose
/// entries override earlier sources).
///
/// Propagates config read errors for `mailmap.blob` and `mailmap.file`, and
/// fails closed when an explicitly configured `mailmap.blob` cannot be
/// resolved, is not a blob, exceeds `MAX_MAILMAP_BYTES`, or fails to read.
pub(crate) async fn load_mailmap_for_repo(
    workdir: &Path,
    storage: &ClientStorage,
) -> CliResult<Vec<MailmapEntry>> {
    let mut entries = Vec::new();
    if !util::global_bare_context_active() {
        append_mailmap_file(&mut entries, &workdir.join(".mailmap"))?;
    }

    let configured_blob = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "mailmap.blob",
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!("failed to read config 'mailmap.blob': {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?
    .filter(|value| !value.trim().is_empty());

    if let Some(spec) = configured_blob {
        append_mailmap_blob(&mut entries, storage, &spec, true).await?;
    } else if util::global_bare_context_active() {
        append_mailmap_blob(&mut entries, storage, "HEAD:.mailmap", false).await?;
    }

    let configured_file = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "mailmap.file",
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!("failed to read config 'mailmap.file': {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?
    .filter(|value| !value.trim().is_empty());

    if let Some(raw_path) = configured_file {
        let configured_path = expand_mailmap_path(&raw_path, workdir);
        append_mailmap_file(&mut entries, &configured_path)?;
    }
    Ok(entries)
}

fn expand_mailmap_path(raw: &str, workdir: &Path) -> PathBuf {
    let expanded = if raw == "~" {
        crate::utils::util::home_dir().unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(rest) = raw.strip_prefix("~/") {
        crate::utils::util::home_dir()
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        workdir.join(expanded)
    }
}

async fn append_mailmap_blob(
    entries: &mut Vec<MailmapEntry>,
    storage: &ClientStorage,
    spec: &str,
    required: bool,
) -> CliResult<()> {
    let oid = match util::resolve_object_spec_typed(spec).await {
        Ok(oid) => oid,
        Err(util::CommitBaseError::HeadUnborn | util::CommitBaseError::InvalidReference(_))
            if !required =>
        {
            return Ok(());
        }
        Err(util::CommitBaseError::ReadFailure(detail)) => {
            return Err(CliError::fatal(format!(
                "failed to resolve mailmap.blob '{spec}': {detail}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        Err(util::CommitBaseError::CorruptReference(detail)) => {
            return Err(CliError::fatal(format!(
                "failed to resolve mailmap.blob '{spec}': {detail}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "unable to resolve mailmap.blob '{spec}': {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
    };

    let obj_type = match storage.get_object_type_bounded(&oid) {
        Ok(obj_type) => obj_type,
        Err(GitError::ObjectNotFound(_)) if !required => return Ok(()),
        Err(GitError::ObjectNotFound(detail)) => {
            return Err(CliError::fatal(format!(
                "mailmap.blob '{spec}' ({oid}) not found: {detail}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        Err(GitError::IOError(error)) => {
            return Err(CliError::fatal(format!(
                "failed to read mailmap.blob '{spec}' ({oid}): {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to inspect mailmap.blob '{spec}' ({oid}): {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
    };

    if obj_type != ObjectType::Blob {
        if !required {
            return Ok(());
        }
        return Err(CliError::fatal(format!(
            "mailmap.blob '{spec}' ({oid}) is a {obj_type}, expected a blob"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    let (bytes, _) = match storage.get_typed_with_limit(&oid, MAX_MAILMAP_BYTES) {
        Ok(loaded) => loaded,
        Err(GitError::ObjectNotFound(_)) if !required => return Ok(()),
        Err(GitError::ObjectNotFound(detail)) => {
            return Err(CliError::fatal(format!(
                "mailmap.blob '{spec}' ({oid}) not found: {detail}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        Err(GitError::IOError(error)) => {
            return Err(CliError::fatal(format!(
                "failed to read mailmap.blob '{spec}' ({oid}): {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to read mailmap.blob '{spec}' ({oid}): {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
    };
    if (bytes.len() as u64) > MAX_MAILMAP_BYTES {
        return Err(CliError::fatal(format!(
            "mailmap.blob '{spec}' exceeds maximum supported size ({MAX_MAILMAP_BYTES} bytes)"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    let text = String::from_utf8_lossy(&bytes);
    entries.extend(text.lines().filter_map(parse_mailmap_line));
    Ok(())
}

fn append_mailmap_file(entries: &mut Vec<MailmapEntry>, path: &std::path::Path) -> CliResult<()> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to read mailmap '{}': {error}",
                path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    if !meta.is_file() {
        return Ok(());
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to read mailmap '{}': {error}",
                path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    let mut raw = Vec::new();
    file.take(MAX_MAILMAP_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to read mailmap '{}': {error}",
                path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if (raw.len() as u64) > MAX_MAILMAP_BYTES {
        return Err(CliError::fatal(format!(
            "mailmap '{}' exceeds maximum supported size ({MAX_MAILMAP_BYTES} bytes)",
            path.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    let text = String::from_utf8_lossy(&raw);
    entries.extend(text.lines().filter_map(parse_mailmap_line));
    Ok(())
}

/// Parse a single `.mailmap` line into an entry, skipping comments/blanks and
/// malformed lines.
fn parse_mailmap_line(line: &str) -> Option<MailmapEntry> {
    let line = match line.split_once('#') {
        Some((before, _)) => before,
        None => line,
    };
    let line = line.trim();
    if line.is_empty() {
        return None;
    }

    // Find the first and optional second `<...>` email span.
    let first_open = line.find('<')?;
    let first_close = line[first_open..].find('>')? + first_open;
    let new_email = line[first_open + 1..first_close].trim().to_string();
    let new_name = line[..first_open].trim().to_string();

    let rest = &line[first_close + 1..];
    if let Some(second_open) = rest.find('<') {
        let second_close = rest[second_open..].find('>')? + second_open;
        let old_email = rest[second_open + 1..second_close].trim().to_string();
        let old_name = rest[..second_open].trim();
        Some(MailmapEntry {
            new_name,
            new_email,
            old_name: (!old_name.is_empty()).then(|| old_name.to_string()),
            old_email,
        })
    } else {
        // One email: the entry keys on that same email.
        Some(MailmapEntry {
            new_email: new_email.clone(),
            new_name,
            old_name: None,
            old_email: new_email,
        })
    }
}

/// Resolve `(name, email)` through the mailmap. A `(name, email)` entry wins
/// over an email-only entry, matching Git.
fn resolve(mailmap: &[MailmapEntry], name: &str, email: &str) -> (String, String) {
    let email_lc = email.to_ascii_lowercase();

    // Later entries override earlier ones, and names/emails match ASCII
    // case-insensitively (Git's `strcasecmp`).
    let pick = |with_name: bool| {
        mailmap.iter().rev().find(|e| {
            e.old_email.eq_ignore_ascii_case(&email_lc)
                && match (&e.old_name, with_name) {
                    (Some(old), true) => old.eq_ignore_ascii_case(name),
                    (None, false) => true,
                    _ => false,
                }
        })
    };

    if let Some(entry) = pick(true).or_else(|| pick(false)) {
        let out_name = if entry.new_name.is_empty() {
            name.to_string()
        } else {
            entry.new_name.clone()
        };
        return (out_name, entry.new_email.clone());
    }
    (name.to_string(), email.to_string())
}

/// Apply a loaded mailmap to one identity (used by `shortlog`); an empty map is
/// an identity function.
pub(crate) fn map_identity(entries: &[MailmapEntry], name: &str, email: &str) -> (String, String) {
    resolve(entries, name, email)
}

/// Rewrite `author`/`committer` headers on commits and `tagger` headers on
/// annotated tags using `entries`, preserving all other headers (including
/// `gpgsig`) and the message body byte-for-byte.
pub(crate) fn apply_mailmap_to_object_bytes(
    entries: &[MailmapEntry],
    obj_type: ObjectType,
    data: &[u8],
) -> Vec<u8> {
    if entries.is_empty() || !matches!(obj_type, ObjectType::Commit | ObjectType::Tag) {
        return data.to_vec();
    }
    let prefixes: &[&[u8]] = match obj_type {
        ObjectType::Commit => &[b"author ", b"committer "],
        ObjectType::Tag => &[b"tagger "],
        _ => return data.to_vec(),
    };

    let mut out = Vec::with_capacity(data.len());
    let mut pos = 0usize;
    let mut in_header = true;

    while pos < data.len() {
        let line_end = data[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel + 1)
            .unwrap_or(data.len());
        let line = &data[pos..line_end];
        if !in_header {
            out.extend_from_slice(&data[pos..]);
            break;
        }
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        if content.is_empty() {
            in_header = false;
            out.extend_from_slice(line);
            pos = line_end;
            continue;
        }
        let mut rewritten = false;
        for &prefix in prefixes {
            if let Some(rest) = content.strip_prefix(prefix)
                && let Ok(rest_str) = std::str::from_utf8(rest)
                && let Some(open) = rest_str.find('<')
                && let Some(rel_close) = rest_str[open + 1..].find('>')
            {
                let close = open + 1 + rel_close;
                let raw_name = &rest_str[..open];
                let name = raw_name.strip_suffix(' ').unwrap_or(raw_name.trim_end());
                let email = &rest_str[open + 1..close];
                let tail = &rest_str[close + 1..];
                let (new_name, new_email) = resolve(entries, name, email);
                out.extend_from_slice(prefix);
                if !new_name.is_empty() {
                    out.extend_from_slice(new_name.as_bytes());
                    out.push(b' ');
                }
                out.push(b'<');
                out.extend_from_slice(new_email.as_bytes());
                out.push(b'>');
                out.extend_from_slice(tail.as_bytes());
                if line.ends_with(b"\n") {
                    out.push(b'\n');
                }
                rewritten = true;
                break;
            }
        }
        if !rewritten {
            out.extend_from_slice(line);
        }
        pos = line_end;
    }
    out
}

/// Parse a contact following Git's `check-mailmap` rules (ADR-I1042-02):
/// when `<` is followed by `>`, the name is the text before `<` with trailing
/// whitespace trimmed (leading whitespace preserved) and the email is the
/// verbatim text between `<` and the first following `>`; otherwise the name
/// is empty and the entire input is treated verbatim as the email.
fn parse_contact(input: &str) -> (String, String) {
    if let Some(open) = input.find('<')
        && let Some(rel_close) = input[open + 1..].find('>')
    {
        let close = open + 1 + rel_close;
        let name = input[..open].trim_end().to_string();
        let email = input[open + 1..close].to_string();
        return (name, email);
    }
    (String::new(), input.to_string())
}

fn format_contact(name: &str, email: &str) -> String {
    if name.is_empty() {
        format!("<{email}>")
    } else {
        format!("{name} <{email}>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(lines: &str) -> Vec<MailmapEntry> {
        lines.lines().filter_map(parse_mailmap_line).collect()
    }

    #[test]
    fn maps_commit_email_to_proper_name_and_email() {
        let m = map("Proper Name <proper@example.com> <commit@example.com>\n");
        let (n, e) = resolve(&m, "Whoever", "commit@example.com");
        assert_eq!(n, "Proper Name");
        assert_eq!(e, "proper@example.com");
    }

    #[test]
    fn name_plus_email_entry_wins_over_email_only() {
        let m = map("Email Only <eo@x> <c@x>\nName Plus <np@x> Commit Name <c@x>\n");
        let (n, e) = resolve(&m, "Commit Name", "c@x");
        assert_eq!((n.as_str(), e.as_str()), ("Name Plus", "np@x"));
        // A different name with the same email falls back to the email-only rule.
        let (n2, e2) = resolve(&m, "Someone Else", "c@x");
        assert_eq!((n2.as_str(), e2.as_str()), ("Email Only", "eo@x"));
    }

    #[test]
    fn unmatched_contact_is_unchanged() {
        let m = map("Proper <p@x> <c@x>\n");
        let (n, e) = resolve(&m, "Nobody", "nobody@x");
        assert_eq!((n.as_str(), e.as_str()), ("Nobody", "nobody@x"));
    }

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let m = map("# comment\n\nProper <p@x> <c@x>\n");
        assert_eq!(m.len(), 1);
    }
}
