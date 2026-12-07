//! `libra mktree` — build one or more tree objects from `ls-tree`-formatted
//! entries read on standard input and print the resulting tree object id(s).
//!
//! Plumbing counterpart to `ls-tree` (DFP-07 / #809).

use std::{
    cmp::Ordering,
    collections::HashSet,
    io::{self, BufRead, BufReader, Write},
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{tree::TreeItemMode, types::ObjectType},
};
use serde::Serialize;

use crate::utils::{
    client_storage::ClientStorage,
    error::{CliError, CliResult, StableErrorCode},
    output::{OutputConfig, emit_json_data},
    util,
};

/// Maximum bytes read for a single input record (`<mode> <type> <oid>\t<path>`).
const MAX_MKTREE_RECORD_BYTES: usize = 1024 * 1024;
/// Maximum total bytes read from standard input across a single `mktree` run.
const MAX_MKTREE_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum number of entries allowed in a single constructed tree object.
const MAX_MKTREE_ENTRIES: usize = 500_000;
/// Maximum number of trees constructed across a single `mktree --batch` run.
const MAX_MKTREE_BATCHES: usize = 16_384;

/// Raw tree entry retaining exact pathname bytes (including non-UTF-8 paths).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawTreeEntry {
    mode: TreeItemMode,
    id: ObjectHash,
    name: Vec<u8>,
}

/// `--help` examples (cross-cutting EXAMPLES contract).
pub const MKTREE_EXAMPLES: &str = "\
EXAMPLES:
    libra ls-tree HEAD | libra mktree              Build a tree object from ls-tree output
    libra ls-tree -z HEAD | libra mktree -z        Read NUL-terminated entries from stdin
    libra mktree --missing < tree.txt              Allow missing objects referenced by entries
    libra mktree --batch < trees.txt               Build multiple trees separated by blank lines";

/// Build a tree-object from `ls-tree`-formatted text on standard input.
#[derive(Parser, Debug)]
#[command(after_help = MKTREE_EXAMPLES)]
pub struct MktreeArgs {
    /// Read NUL-terminated input records instead of newline-terminated lines.
    #[clap(short = 'z')]
    pub null_terminated: bool,

    /// Allow missing objects referenced by tree entries instead of failing.
    #[clap(long = "missing")]
    pub missing: bool,

    /// Build multiple tree objects separated by blank lines (or empty NUL records under `-z`).
    #[clap(long = "batch")]
    pub batch: bool,
}

#[derive(Debug, Serialize)]
struct MktreeOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<String>,
    trees: Vec<String>,
}

/// CLI entry point for `libra mktree`.
pub async fn execute(args: MktreeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point for `libra mktree`.
///
/// # Side Effects
/// - Writes one (or in `--batch` mode, zero or more) `Tree` objects into the
///   repository's object store (preserving active SHA-1/SHA-256 hash format).
/// - Prints the resulting tree OID(s) to stdout (or JSON envelope when `--json`).
///
/// # Errors
/// - Fails with `RepoNotFound` when invoked outside a Libra repository.
/// - Fails with exit 128 on malformed input lines, invalid/duplicate entry
///   names, mismatched mode/type, missing/corrupt objects (unless `--missing`),
///   or input exceeding bounded memory caps.
pub async fn execute_safe(args: MktreeArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    let storage = util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut stdout_writer = if !output.is_json() && !output.quiet {
        Some(io::stdout())
    } else {
        None
    };

    let collect_results = output.is_json();
    let trees = run_mktree_reader(
        &args,
        &mut reader,
        &storage,
        stdout_writer.as_mut(),
        collect_results,
    )?;

    if output.is_json() {
        let single = (!args.batch).then(|| trees.first().cloned()).flatten();
        emit_json_data(
            "mktree",
            &MktreeOutput {
                tree: single,
                trees,
            },
            output,
        )?;
    }
    Ok(())
}

fn check_mktree_batch_limit(batch_count: &mut usize) -> CliResult<()> {
    if *batch_count >= MAX_MKTREE_BATCHES {
        return Err(CliError::fatal(format!(
            "mktree batch count exceeds maximum limit ({MAX_MKTREE_BATCHES})"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }
    *batch_count += 1;
    Ok(())
}

fn run_mktree_reader<R: BufRead, W: Write>(
    args: &MktreeArgs,
    reader: &mut R,
    storage: &ClientStorage,
    mut writer: Option<&mut W>,
    collect_results: bool,
) -> CliResult<Vec<String>> {
    let delim = if args.null_terminated { b'\0' } else { b'\n' };
    let mut total_bytes = 0u64;
    let mut batch_count = 0usize;
    let mut results = Vec::new();
    let mut items: Vec<RawTreeEntry> = Vec::new();
    let mut seen_names: HashSet<Vec<u8>> = HashSet::new();
    let mut saw_any_record_for_batch = false;
    let mut stored_empty_tree: Option<ObjectHash> = None;

    loop {
        let Some(record) = read_record_bounded(reader, delim, &mut total_bytes)? else {
            break;
        };
        if record.is_empty() {
            if args.batch {
                check_mktree_batch_limit(&mut batch_count)?;
                let batch_items = std::mem::take(&mut items);
                let tree_id = if batch_items.is_empty() {
                    if let Some(cached) = stored_empty_tree {
                        cached
                    } else {
                        let id = build_and_store_tree(batch_items, storage)?;
                        stored_empty_tree = Some(id);
                        id
                    }
                } else {
                    build_and_store_tree(batch_items, storage)?
                };
                seen_names.clear();
                saw_any_record_for_batch = false;
                let hex = tree_id.to_string();
                emit_tree_oid(&hex, writer.as_deref_mut())?;
                if collect_results {
                    results.push(hex);
                }
                continue;
            }
            break;
        }

        saw_any_record_for_batch = true;
        if items.len() >= MAX_MKTREE_ENTRIES {
            return Err(CliError::fatal(format!(
                "mktree entry count exceeds maximum limit ({MAX_MKTREE_ENTRIES})"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
        }

        let item = parse_mktree_record(&record, args.null_terminated)?;
        if !seen_names.insert(item.name.clone()) {
            let display = String::from_utf8_lossy(&item.name);
            return Err(
                CliError::fatal(format!("duplicate entry '{display}' in tree input"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128),
            );
        }
        validate_mktree_object(&item, args.missing, storage)?;
        items.push(item);
    }

    if !args.batch || saw_any_record_for_batch {
        check_mktree_batch_limit(&mut batch_count)?;
        let tree_id = if items.is_empty() {
            if let Some(cached) = stored_empty_tree {
                cached
            } else {
                build_and_store_tree(items, storage)?
            }
        } else {
            build_and_store_tree(items, storage)?
        };
        let hex = tree_id.to_string();
        emit_tree_oid(&hex, writer)?;
        if collect_results {
            results.push(hex);
        }
    }

    Ok(results)
}

fn emit_tree_oid<W: Write>(oid: &str, writer: Option<&mut W>) -> CliResult<()> {
    if let Some(out) = writer {
        writeln!(out, "{oid}").map_err(|err| {
            CliError::io(format!("failed to write mktree output: {err}")).with_exit_code(128)
        })?;
        out.flush().map_err(|err| {
            CliError::io(format!("failed to flush mktree output: {err}")).with_exit_code(128)
        })?;
    }
    Ok(())
}

/// Read one delimited record from `reader` enforcing both per-record and
/// aggregate byte caps without allocating unbounded memory. Returns `Ok(None)`
/// on clean EOF before any bytes of a new record.
fn read_record_bounded<R: BufRead>(
    reader: &mut R,
    delim: u8,
    total_bytes: &mut u64,
) -> CliResult<Option<Vec<u8>>> {
    let mut record = Vec::new();
    loop {
        let available = reader.fill_buf().map_err(|err| {
            CliError::fatal(format!("failed to read mktree input: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
        if available.is_empty() {
            if record.is_empty() {
                return Ok(None);
            }
            return Ok(Some(record));
        }

        let found = available.iter().position(|&b| b == delim);
        let consume_len = match found {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        let payload_len = found.unwrap_or(available.len());

        *total_bytes = total_bytes.saturating_add(consume_len as u64);
        if *total_bytes > MAX_MKTREE_TOTAL_BYTES {
            return Err(CliError::fatal(format!(
                "mktree input exceeds maximum total size ({MAX_MKTREE_TOTAL_BYTES} bytes)"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
        }
        if record.len().saturating_add(payload_len) > MAX_MKTREE_RECORD_BYTES {
            return Err(CliError::fatal(format!(
                "mktree input line exceeds maximum length ({MAX_MKTREE_RECORD_BYTES} bytes)"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
        }

        record.extend_from_slice(&available[..payload_len]);
        reader.consume(consume_len);
        if found.is_some() {
            return Ok(Some(record));
        }
    }
}

fn parse_mktree_record(record: &[u8], null_terminated: bool) -> CliResult<RawTreeEntry> {
    let input_err = || {
        let preview = String::from_utf8_lossy(record);
        CliError::fatal(format!("input format error: {preview}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    };

    let Some(tab_pos) = record.iter().position(|&b| b == b'\t') else {
        return Err(input_err());
    };
    let meta_str = std::str::from_utf8(&record[..tab_pos]).map_err(|_| input_err())?;
    let raw_path_bytes = &record[tab_pos + 1..];

    let fields: Vec<&str> = meta_str.split_whitespace().collect();
    if fields.len() != 3 && fields.len() != 4 {
        return Err(input_err());
    }
    let mode_str = fields[0];
    let type_str = fields[1];
    let oid_str = fields[2];

    let mode_val = u32::from_str_radix(mode_str, 8).map_err(|_| input_err())?;
    let mode = match mode_val {
        0o040000 => TreeItemMode::Tree,
        0o100644 => TreeItemMode::Blob,
        0o100755 => TreeItemMode::BlobExecutable,
        0o120000 => TreeItemMode::Link,
        0o160000 => TreeItemMode::Commit,
        _ => {
            return Err(CliError::fatal(format!("invalid mode '{mode_str}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
    };

    let expected_type_str = match mode {
        TreeItemMode::Tree => "tree",
        TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => "blob",
        TreeItemMode::Commit => "commit",
    };
    if type_str != expected_type_str {
        return Err(CliError::fatal(format!(
            "object type '{type_str}' does not match mode '{mode_str}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }

    let expected_hex_len = git_internal::hash::get_hash_kind().hex_len();
    if oid_str.len() != expected_hex_len {
        return Err(input_err());
    }
    let id = crate::internal::object_format::parse_repo_oid(oid_str).map_err(|_| input_err())?;

    let name = if !null_terminated && raw_path_bytes.starts_with(b"\"") {
        unquote_c_style_bytes(raw_path_bytes).ok_or_else(input_err)?
    } else {
        raw_path_bytes.to_vec()
    };

    if name.is_empty()
        || name == b"."
        || name == b".."
        || name.contains(&b'/')
        || name.contains(&b'\0')
    {
        let display = String::from_utf8_lossy(&name);
        return Err(CliError::fatal(format!(
            "invalid path '{display}': mktree accepts single-level tree entry names only"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }

    Ok(RawTreeEntry { mode, id, name })
}

/// Unquote a Git C-style quoted pathname (`"..."`, matching Git's `quote.c`).
fn unquote_c_style_bytes(input: &[u8]) -> Option<Vec<u8>> {
    if input.len() < 2 || input[0] != b'"' || input[input.len() - 1] != b'"' {
        return None;
    }
    let inner = &input[1..input.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0usize;
    while i < inner.len() {
        let b = inner[i];
        if b != b'\\' {
            if b == b'"' {
                return None;
            }
            out.push(b);
            i += 1;
            continue;
        }
        i += 1;
        let esc = *inner.get(i)?;
        match esc {
            b'a' => {
                out.push(0x07);
                i += 1;
            }
            b'b' => {
                out.push(0x08);
                i += 1;
            }
            b'f' => {
                out.push(0x0c);
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'v' => {
                out.push(0x0b);
                i += 1;
            }
            b'\\' => {
                out.push(b'\\');
                i += 1;
            }
            b'"' => {
                out.push(b'"');
                i += 1;
            }
            b'0'..=b'3' => {
                let d1 = esc - b'0';
                let d2 = *inner.get(i + 1)?;
                let d3 = *inner.get(i + 2)?;
                if !(b'0'..=b'7').contains(&d2) || !(b'0'..=b'7').contains(&d3) {
                    return None;
                }
                let val = (d1 << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                out.push(val);
                i += 3;
            }
            _ => return None,
        }
    }
    Some(out)
}

fn validate_mktree_object(
    item: &RawTreeEntry,
    allow_missing: bool,
    storage: &ClientStorage,
) -> CliResult<()> {
    let expected = match item.mode {
        TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => ObjectType::Blob,
        TreeItemMode::Tree => ObjectType::Tree,
        // Gitlinks (`160000 commit <oid>`) reference submodule commits that are
        // not required to exist in the superproject's object store.
        TreeItemMode::Commit => return Ok(()),
    };

    let display = String::from_utf8_lossy(&item.name);
    match storage.get_object_type(&item.id) {
        Ok(actual) if actual == expected => Ok(()),
        Ok(actual) => Err(CliError::fatal(format!(
            "entry '{display}' object {} is a {}, expected {}",
            item.id, actual, expected
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128)),
        Err(GitError::ObjectNotFound(_)) if allow_missing => Ok(()),
        Err(GitError::ObjectNotFound(_)) => Err(CliError::fatal(format!(
            "entry '{display}' object {} is unavailable",
            item.id
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(128)),
        Err(err) => Err(CliError::fatal(format!(
            "failed to inspect entry '{display}' object {}: {err}",
            item.id
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128)),
    }
}

/// Git canonical tree ordering: compare entry names byte-for-byte with a
/// virtual trailing `'/'` appended to subtree entries (`040000`).
fn compare_git_tree_items(a: &RawTreeEntry, b: &RawTreeEntry) -> Ordering {
    let a_bytes = a.name.as_slice();
    let b_bytes = b.name.as_slice();
    let a_is_tree = a.mode == TreeItemMode::Tree;
    let b_is_tree = b.mode == TreeItemMode::Tree;

    let min_len = a_bytes.len().min(b_bytes.len());
    match a_bytes[..min_len].cmp(&b_bytes[..min_len]) {
        Ordering::Equal => {
            let a_next = a_bytes.get(min_len).copied().or(a_is_tree.then_some(b'/'));
            let b_next = b_bytes.get(min_len).copied().or(b_is_tree.then_some(b'/'));
            a_next.cmp(&b_next)
        }
        other => other,
    }
}

/// Canonical Git tree object mode prefix (note: subtrees strip the leading `0`:
/// `40000`, matching Git's `tree.c` serialization).
fn tree_entry_mode_bytes(mode: TreeItemMode) -> &'static [u8] {
    match mode {
        TreeItemMode::Tree => b"40000",
        TreeItemMode::Blob => b"100644",
        TreeItemMode::BlobExecutable => b"100755",
        TreeItemMode::Link => b"120000",
        TreeItemMode::Commit => b"160000",
    }
}

/// Serialize sorted raw tree entries into Git's binary tree object payload
/// (`<mode> <raw_name>\0<raw_oid>` per entry), preserving arbitrary non-UTF-8
/// path bytes verbatim.
fn serialize_raw_tree(items: &[RawTreeEntry]) -> Vec<u8> {
    let mut raw = Vec::new();
    for entry in items {
        raw.extend_from_slice(tree_entry_mode_bytes(entry.mode));
        raw.push(b' ');
        raw.extend_from_slice(&entry.name);
        raw.push(0);
        raw.extend_from_slice(entry.id.as_ref());
    }
    raw
}

fn build_and_store_tree(
    mut items: Vec<RawTreeEntry>,
    storage: &ClientStorage,
) -> CliResult<ObjectHash> {
    items.sort_by(compare_git_tree_items);
    let raw_tree = serialize_raw_tree(&items);
    let tree_id = ObjectHash::from_type_and_data(ObjectType::Tree, &raw_tree);
    storage
        .put(&tree_id, &raw_tree, ObjectType::Tree)
        .map_err(|err| {
            CliError::fatal(format!("failed to store tree object '{tree_id}': {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
        })?;
    Ok(tree_id)
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn unquote_c_style_handles_escapes_and_octal() {
        assert_eq!(
            unquote_c_style_bytes(br#""a\tb\nc\\d\"e""#),
            Some(b"a\tb\nc\\d\"e".to_vec())
        );
        assert_eq!(
            unquote_c_style_bytes(br#""\303\251""#),
            Some("é".as_bytes().to_vec())
        );
        assert_eq!(unquote_c_style_bytes(br#""unterminated"#), None);
        assert_eq!(unquote_c_style_bytes(br#""bad\xescape""#), None);
    }

    #[test]
    fn git_tree_sort_treats_directories_with_trailing_slash() {
        let oid = ObjectHash::from_str("ce013625030ba8dba906f756967f9e9ca394464a").unwrap();
        // In ASCII: '-' (45) < '.' (46) < '/' (47).
        // Git sorts: "foo-bar" < "foo.txt" < "foo" (dir -> "foo/") < "foo0".
        let mut items = [
            RawTreeEntry {
                mode: TreeItemMode::Blob,
                id: oid,
                name: b"foo0".to_vec(),
            },
            RawTreeEntry {
                mode: TreeItemMode::Tree,
                id: oid,
                name: b"foo".to_vec(),
            },
            RawTreeEntry {
                mode: TreeItemMode::Blob,
                id: oid,
                name: b"foo.txt".to_vec(),
            },
            RawTreeEntry {
                mode: TreeItemMode::Blob,
                id: oid,
                name: b"foo-bar".to_vec(),
            },
        ];
        items.sort_by(compare_git_tree_items);
        let names: Vec<&[u8]> = items.iter().map(|i| i.name.as_slice()).collect();
        assert_eq!(
            names,
            vec![&b"foo-bar"[..], &b"foo.txt"[..], &b"foo"[..], &b"foo0"[..]]
        );
    }

    #[test]
    #[serial_test::serial(hash_kind)]
    fn parse_record_accepts_standard_quoted_non_utf8_and_rejects_nested_paths() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let oid = "ce013625030ba8dba906f756967f9e9ca394464a";
        let line = format!("100644 blob {oid}\t\"a\\tb\"");
        let parsed = parse_mktree_record(line.as_bytes(), false).expect("quoted path");
        assert_eq!(parsed.mode, TreeItemMode::Blob);
        assert_eq!(parsed.name, b"a\tb");

        let nul_line = format!("100755 blob {oid}\tscript.sh");
        let parsed_nul = parse_mktree_record(nul_line.as_bytes(), true).expect("nul path");
        assert_eq!(parsed_nul.mode, TreeItemMode::BlobExecutable);
        assert_eq!(parsed_nul.name, b"script.sh");

        let mut raw_non_utf8 = format!("100644 blob {oid}\t").into_bytes();
        raw_non_utf8.extend_from_slice(b"bad\xffname");
        let parsed_raw = parse_mktree_record(&raw_non_utf8, true).expect("raw non-utf8 path");
        assert_eq!(parsed_raw.name, b"bad\xffname");

        let nested = format!("100644 blob {oid}\tdir/file");
        assert!(parse_mktree_record(nested.as_bytes(), false).is_err());

        let wrong_type = format!("100644 tree {oid}\tfile");
        assert!(parse_mktree_record(wrong_type.as_bytes(), false).is_err());
    }

    #[test]
    #[serial_test::serial(hash_kind)]
    fn batch_mode_rejects_excessive_empty_records_and_skips_retention_when_streaming() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("create objects dir");
        let storage = ClientStorage::init_local_existing(objects_dir);

        let args = MktreeArgs {
            null_terminated: true,
            missing: false,
            batch: true,
        };

        // 1. Streaming mode (`collect_results = false`) retains zero OIDs.
        let small_input = vec![0u8; 4];
        let mut small_reader = io::Cursor::new(small_input);
        let mut sink = Vec::new();
        let retained =
            run_mktree_reader(&args, &mut small_reader, &storage, Some(&mut sink), false)
                .expect("small streaming batch succeeds");
        assert!(retained.is_empty(), "streaming mode must not retain OIDs");
        assert_eq!(String::from_utf8_lossy(&sink).lines().count(), 4);

        // 2. Exceeding MAX_MKTREE_BATCHES fails closed with LBR-IO-001 (exit 128).
        let huge_input = vec![0u8; MAX_MKTREE_BATCHES + 5];
        let mut huge_reader = io::Cursor::new(huge_input);
        let mut sink2 = io::sink();
        let err = run_mktree_reader(&args, &mut huge_reader, &storage, Some(&mut sink2), false)
            .expect_err("exceeding MAX_MKTREE_BATCHES must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(err.exit_code(), 128);
        assert!(err.message().contains("batch count exceeds maximum limit"));
    }
}
