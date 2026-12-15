//! `libra commit-tree` — plumbing (lore.md §1.15): wrap an existing tree +
//! parents + message into a commit OBJECT, with zero side effects on the
//! index, worktree, HEAD, or any ref (publishing is the caller's job via
//! `update-ref`, whose protect/archive policy already guards head writes).
//! Together with `update-index --index-file` / `write-tree --index-file`
//! this closes the Git-idiomatic off-worktree revision-composition loop.
//!
//! Intentional differences from `git commit-tree` (documented in
//! COMPATIBILITY.md): empty messages are refused (the repo-wide
//! D-empty-message rule — replaying foreign history with empty messages
//! needs porcelain-side allowances first); commits are always UNSIGNED in
//! v1 (git honors `commit.gpgsign` here — vault signing is a recorded
//! follow-up); `-m`/`-F` may be combined but paragraphs append in group
//! order (all `-m` first, then all `-F`) rather than argv interleaving;
//! TTY with no `-m`/`-F` is a usage error rather than an interactive wait.
//!
//! Message byte semantics match Git `builtin/commit-tree.c:60-90,140-145`:
//! `-m` appends each paragraph and completes its trailing newline via
//! `complete_line` without stripping existing trailing newlines; `-F <file>`
//! (`-` = stdin) and bare piped stdin are read verbatim without appending a
//! trailing newline; subsequent fragments are separated by a single `'\n'`.
//! `-F <file>` reads are non-blocking and regular-file-validated on the opened
//! descriptor, and all message inputs share a bounded 16 MiB size cap.

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use serde::Serialize;

use crate::{
    command::{get_target_commit, load_object, save_object},
    common_utils::format_commit_msg,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util,
    },
};

pub const COMMIT_TREE_EXAMPLES: &str = "\
EXAMPLES:
    libra commit-tree <tree> -m 'message'             Root commit from a tree
    libra commit-tree <tree> -p HEAD -m 'message'     One parent
    libra commit-tree <tree> -p A -p B -m 'merge'     Merge commit
    echo 'msg' | libra commit-tree <tree> -p HEAD     Message from stdin
    libra commit-tree HEAD -m 'reuse tree'            Commit-ish peels to its tree

NOTES:
    Pure plumbing: writes ONE commit object and prints its OID — the index,
    worktree, HEAD, and refs are untouched (publish with `libra update-ref`).
    Compose the tree first: `update-index --index-file <scratch> --cacheinfo
    … && write-tree --index-file <scratch>`.
    Message bytes match Git: `-m` ensures a trailing newline per paragraph
    without stripping existing newlines, while `-F <file>` and stdin are read
    verbatim without appending a trailing newline.";

/// Create a commit object from an existing tree (plumbing; no ref updates).
#[derive(Parser, Debug)]
#[command(after_help = COMMIT_TREE_EXAMPLES)]
pub struct CommitTreeArgs {
    /// The tree to commit (a tree OID; commit-ish/ref/tag peel to their tree).
    pub tree: String,

    /// Parent commit (repeatable; order preserved; duplicates ignored with a
    /// warning, like Git).
    #[arg(short = 'p', value_name = "PARENT")]
    pub parents: Vec<String>,

    /// Commit message paragraph (repeatable; ensures trailing newline, joined by
    /// blank lines without stripping existing newlines).
    #[arg(short = 'm', value_name = "MESSAGE")]
    pub message: Vec<String>,

    /// Read message verbatim from a regular file (`-` = stdin; repeatable; no
    /// trailing newline appended).
    #[arg(short = 'F', value_name = "FILE")]
    pub file: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CommitTreeOutput {
    commit: String,
}

/// Maximum cumulative commit message size accepted across `-m`, `-F`, and
/// stdin (16 MiB), matching `commit`'s `MAX_COMMIT_MESSAGE_BYTES` cap.
const MAX_COMMIT_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Mirror Git's `strbuf_complete_line`: append `'\n'` only when `buf` is
/// non-empty and does not already end with `'\n'`.
fn complete_line(buf: &mut String) {
    if !buf.is_empty() && !buf.ends_with('\n') {
        buf.push('\n');
    }
}

fn read_bounded_utf8<R: std::io::Read>(
    reader: R,
    remaining_bytes: u64,
    total_limit: u64,
    source_desc: &str,
) -> CliResult<String> {
    use std::io::Read;

    let mut bytes = Vec::new();
    let mut limited = reader.take(remaining_bytes.saturating_add(1));
    limited.read_to_end(&mut bytes).map_err(|e| {
        CliError::fatal(format!("failed to read {source_desc}: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if bytes.len() as u64 > remaining_bytes {
        return Err(CliError::fatal(format!(
            "failed to read {source_desc}: commit message exceeds maximum supported size of {total_limit} bytes"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    String::from_utf8(bytes).map_err(|e| {
        CliError::fatal(format!("failed to read {source_desc}: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })
}

/// Read a `-F <file>` path safely without blocking on FIFOs/devices or
/// exceeding `remaining_bytes`. On Unix, opens with `O_NONBLOCK` first and
/// checks `file.metadata()?.is_file()` on the opened descriptor (zero pre-open
/// symlink/FIFO TOCTOU), rejecting FIFOs, directories, sockets, and devices
/// (directly or via symlinks) fail-closed.
fn read_regular_message_file_bounded(
    path: &str,
    remaining_bytes: u64,
    total_limit: u64,
) -> CliResult<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::metadata(path).map_err(|e| {
            CliError::fatal(format!("failed to read message file '{path}': {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !meta.is_file() {
            return Err(CliError::fatal(format!(
                "failed to read message file '{path}': not a regular file"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }
    let file = options.open(path).map_err(|e| {
        CliError::fatal(format!("failed to read message file '{path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let meta = file.metadata().map_err(|e| {
        CliError::fatal(format!("failed to read message file '{path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if !meta.is_file() {
        return Err(CliError::fatal(format!(
            "failed to read message file '{path}': not a regular file"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    read_bounded_utf8(
        file,
        remaining_bytes,
        total_limit,
        &format!("message file '{path}'"),
    )
}

/// Assemble the message matching Git `builtin/commit-tree.c:60-90,140-145`:
/// - `-m` paragraphs are appended verbatim and line-completed (`complete_line`)
///   without stripping existing trailing newlines; subsequent fragments are
///   preceded by `'\n'`.
/// - `-F <file>` (`-` = stdin) and bare piped stdin are read verbatim without
///   appending a trailing newline; subsequent `-F` fragments after non-empty
///   content are preceded by `'\n'`.
/// - Group order applies when combining `-m` and `-F` (all `-m` first, then all
///   `-F`; argv interleaving is not preserved, documented).
/// - A TTY with no `-m`/`-F` is a usage error (agent-safe: never hangs).
fn assemble_message_with_io<R: std::io::Read>(
    args: &CommitTreeArgs,
    stdin_is_terminal: bool,
    mut stdin: R,
    max_bytes: u64,
) -> CliResult<String> {
    let mut message = String::new();

    for m in &args.message {
        let sep = u64::from(!message.is_empty());
        let needs_nl = !m.is_empty() && !m.ends_with('\n');
        let added = sep
            .saturating_add(m.len() as u64)
            .saturating_add(u64::from(needs_nl));
        if (message.len() as u64).saturating_add(added) > max_bytes {
            return Err(CliError::fatal(format!(
                "commit message exceeds maximum supported size of {max_bytes} bytes"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(m);
        complete_line(&mut message);
    }

    for f in &args.file {
        let sep = u64::from(!message.is_empty());
        let Some(remaining) = max_bytes.checked_sub((message.len() as u64).saturating_add(sep))
        else {
            return Err(CliError::fatal(format!(
                "commit message exceeds maximum supported size of {max_bytes} bytes"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        };
        let content = if f == "-" {
            read_bounded_utf8(&mut stdin, remaining, max_bytes, "the message from stdin")?
        } else {
            read_regular_message_file_bounded(f, remaining, max_bytes)?
        };
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(&content);
    }

    if args.message.is_empty() && args.file.is_empty() {
        if stdin_is_terminal {
            return Err(CliError::command_usage(
                "no message given (use -m/-F, or pipe the message on stdin)",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        message = read_bounded_utf8(&mut stdin, max_bytes, max_bytes, "the message from stdin")?;
    }

    if message.trim().is_empty() {
        // Repo-wide D-empty-message rule (intentional difference from git
        // plumbing, which accepts empty messages).
        return Err(CliError::command_usage("commit message must not be empty")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(message)
}

fn assemble_message(args: &CommitTreeArgs) -> CliResult<String> {
    use std::io::IsTerminal;

    let stdin = std::io::stdin();
    let is_tty = stdin.is_terminal();
    assemble_message_with_io(args, is_tty, stdin.lock(), MAX_COMMIT_MESSAGE_BYTES)
}

pub async fn execute(args: CommitTreeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: CommitTreeArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let tree_id = crate::command::read_tree::resolve_tree_ish(&args.tree).await?;

    // Parents: each must resolve AND load as a commit; duplicates are
    // ignored with a warning (matching git's behavior, as a warning).
    let mut parents: Vec<ObjectHash> = Vec::new();
    for parent in &args.parents {
        let oid = get_target_commit(parent).await.map_err(|_| {
            CliError::fatal(format!("cannot resolve parent '{parent}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        let _: Commit = load_object(&oid).map_err(|error| {
            CliError::fatal(format!("parent '{parent}' is not a commit: {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        if parents.contains(&oid) {
            crate::utils::error::emit_warning(format!("duplicate parent {oid} ignored"));
        } else {
            parents.push(oid);
        }
    }

    let message = assemble_message(&args)?;
    let (author, committer, _identity) =
        crate::command::commit::create_commit_signatures(None, None).await?;

    // The blank-line header/body separator is the LEADING newline inside the
    // message field (git-internal's Commit::to_data appends the message
    // directly after the committer line) — format_commit_msg provides it,
    // exactly like the porcelain commit path.
    let commit = Commit::new(
        author,
        committer,
        tree_id,
        parents,
        &format_commit_msg(&message, None),
    );
    save_object(&commit, &commit.id).map_err(|error| {
        CliError::fatal(format!("failed to write the commit object: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if output.is_json() {
        return emit_json_data(
            "commit-tree",
            &CommitTreeOutput {
                commit: commit.id.to_string(),
            },
            output,
        );
    }
    if !output.quiet {
        println!("{}", commit.id);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_with(message: &[&str], file: &[&str]) -> CommitTreeArgs {
        CommitTreeArgs {
            tree: "4b825dc642cb6eb9a060e54bf8d69288fbee4904".to_string(),
            parents: Vec::new(),
            message: message.iter().map(|s| (*s).to_string()).collect(),
            file: file.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn assemble_message_stdin_and_file_are_verbatim_without_trailing_newline() {
        let stdin_msg = assemble_message_with_io(
            &args_with(&[], &[]),
            false,
            std::io::Cursor::new(b"Initial commit"),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("stdin verbatim");
        assert_eq!(stdin_msg.as_bytes(), b"Initial commit");

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("msg.txt");
        std::fs::write(&path, b"Initial commit").expect("write msg");
        let file_msg = assemble_message_with_io(
            &args_with(&[], &[path.to_str().unwrap()]),
            true,
            std::io::Cursor::new(b""),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("-F verbatim");
        assert_eq!(file_msg.as_bytes(), b"Initial commit");

        let dash_msg = assemble_message_with_io(
            &args_with(&[], &["-"]),
            false,
            std::io::Cursor::new(b"Initial commit"),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("-F - verbatim");
        assert_eq!(dash_msg.as_bytes(), b"Initial commit");
    }

    #[test]
    fn assemble_message_m_completes_line_and_preserves_existing_newlines() {
        let single = assemble_message_with_io(
            &args_with(&["msg"], &[]),
            true,
            std::io::Cursor::new(b""),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("single -m");
        assert_eq!(single.as_bytes(), b"msg\n");

        let multi = assemble_message_with_io(
            &args_with(&["a", "b"], &[]),
            true,
            std::io::Cursor::new(b""),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("multi -m");
        assert_eq!(multi.as_bytes(), b"a\n\nb\n");

        let trailing_nl = assemble_message_with_io(
            &args_with(&["a\n\n", "b"], &[]),
            true,
            std::io::Cursor::new(b""),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("multi -m with trailing newlines");
        assert_eq!(trailing_nl.as_bytes(), b"a\n\n\nb\n");
    }

    #[test]
    fn assemble_message_multi_file_and_mixed_m_file_match_git_join() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f1 = dir.path().join("f1.txt");
        let f2 = dir.path().join("f2.txt");
        std::fs::write(&f1, b"part1").expect("write f1");
        std::fs::write(&f2, b"part2").expect("write f2");

        let multi_f = assemble_message_with_io(
            &args_with(&[], &[f1.to_str().unwrap(), f2.to_str().unwrap()]),
            true,
            std::io::Cursor::new(b""),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("multi -F");
        assert_eq!(multi_f.as_bytes(), b"part1\npart2");

        let mixed = assemble_message_with_io(
            &args_with(&["subject"], &[f2.to_str().unwrap()]),
            true,
            std::io::Cursor::new(b""),
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("-m and -F");
        assert_eq!(mixed.as_bytes(), b"subject\n\npart2");
    }

    #[test]
    fn assemble_message_enforces_bounded_size_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let big = dir.path().join("big.txt");
        std::fs::write(&big, "x".repeat(33)).expect("write big");

        let err_file = assemble_message_with_io(
            &args_with(&[], &[big.to_str().unwrap()]),
            true,
            std::io::Cursor::new(b""),
            32,
        )
        .expect_err("oversized -F must fail");
        assert_eq!(err_file.stable_code(), StableErrorCode::IoReadFailed);

        let err_stdin = assemble_message_with_io(
            &args_with(&[], &[]),
            false,
            std::io::Cursor::new("x".repeat(33).into_bytes()),
            32,
        )
        .expect_err("oversized stdin must fail");
        assert_eq!(err_stdin.stable_code(), StableErrorCode::IoReadFailed);

        let err_m = assemble_message_with_io(
            &args_with(&["x".repeat(32).as_str()], &[]),
            true,
            std::io::Cursor::new(b""),
            32,
        )
        .expect_err("oversized -m including completed newline must fail");
        assert_eq!(err_m.stable_code(), StableErrorCode::IoReadFailed);

        let exact = assemble_message_with_io(
            &args_with(&["x".repeat(31).as_str()], &[]),
            true,
            std::io::Cursor::new(b""),
            32,
        )
        .expect("message exactly at cap succeeds");
        assert_eq!(exact.len(), 32);
    }

    #[cfg(unix)]
    #[test]
    fn read_message_file_rejects_fifo_and_symlink_to_fifo_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, sync::mpsc, time::Duration};

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("msg.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("CString");
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our test tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let fifo_link = dir.path().join("link-to-fifo");
        std::os::unix::fs::symlink(&fifo, &fifo_link).expect("symlink to fifo");

        for target in [&fifo, &fifo_link] {
            let target_str = target.to_string_lossy().into_owned();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(read_regular_message_file_bounded(
                    &target_str,
                    MAX_COMMIT_MESSAGE_BYTES,
                    MAX_COMMIT_MESSAGE_BYTES,
                ));
            });
            let result = rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reading FIFO or symlink-to-FIFO must reject without blocking");
            let err = result.expect_err("FIFO target must fail closed");
            assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                err.message().contains("not a regular file"),
                "unexpected error: {}",
                err.message()
            );
        }

        // A directory must also fail closed.
        let err_dir = read_regular_message_file_bounded(
            dir.path().to_str().unwrap(),
            MAX_COMMIT_MESSAGE_BYTES,
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect_err("directory must fail closed");
        assert_eq!(err_dir.stable_code(), StableErrorCode::IoReadFailed);

        // A symlink to a regular file reads its bytes verbatim without appending `\n`.
        let regular = dir.path().join("regular.txt");
        std::fs::write(&regular, b"Initial commit").expect("write regular");
        let regular_link = dir.path().join("link-to-regular");
        std::os::unix::fs::symlink(&regular, &regular_link).expect("symlink to regular");
        let content = read_regular_message_file_bounded(
            regular_link.to_str().unwrap(),
            MAX_COMMIT_MESSAGE_BYTES,
            MAX_COMMIT_MESSAGE_BYTES,
        )
        .expect("symlink to regular file should succeed");
        assert_eq!(content.as_bytes(), b"Initial commit");
    }
}
