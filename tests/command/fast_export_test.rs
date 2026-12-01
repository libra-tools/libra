//! Integration tests for `libra fast-export`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
};

use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, configure_identity_via_cli, create_committed_repo_via_cli,
    init_repo_via_cli, run_libra_command, run_libra_command_with_stdin,
};

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn fast_export_emits_a_fast_import_stream() {
    let repo = create_committed_repo_via_cli();
    let result = run_libra_command(&["fast-export"], repo.path());
    assert_eq!(
        result.status.code(),
        Some(0),
        "fast-export failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stream = out(&result);
    assert!(stream.contains("blob\n"), "should emit blobs: {stream}");
    assert!(
        stream.contains("data "),
        "should emit data sections: {stream}"
    );
    assert!(
        stream.contains("commit refs/heads/"),
        "should emit a commit under a branch ref: {stream}"
    );
    assert!(
        stream.contains("deleteall\n"),
        "should reconstruct the tree: {stream}"
    );
    assert!(
        stream.contains("M 100644 :") && stream.contains("tracked.txt"),
        "should emit the tracked file with a mark: {stream}"
    );
    assert!(
        stream.contains("committer ") && stream.contains("author "),
        "should emit author/committer: {stream}"
    );
}

/// A second commit must reference its parent with `from :<mark>` (proving the
/// topological ordering emits parents first).
#[test]
fn fast_export_chains_parents() {
    let repo = repo_with_two_commits();
    let result = run_libra_command(&["fast-export"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert!(
        out(&result).contains("from :"),
        "the child commit should chain to its parent: {}",
        out(&result)
    );
}

#[test]
fn fast_export_accepts_an_explicit_rev() {
    let repo = create_committed_repo_via_cli();
    let result = run_libra_command(&["fast-export", "HEAD"], repo.path());
    assert_eq!(result.status.code(), Some(0));
    assert!(out(&result).contains("commit refs/heads/"));
}

#[test]
fn fast_export_bad_rev_is_an_error() {
    let repo = create_committed_repo_via_cli();
    let result = run_libra_command(&["fast-export", "not-a-rev"], repo.path());
    assert_eq!(result.status.code(), Some(128));
}

#[test]
fn fast_export_outside_repository_is_an_error() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["fast-export"], dir.path());
    assert_eq!(result.status.code(), Some(128));
}

fn repo_with_two_commits() -> TempDir {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    repo
}

fn repo_with_two_roots_unsigned() -> (TempDir, String, String) {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], repo.path()),
        "disable vault signing",
    );

    fs::write(repo.path().join("main.txt"), "main root\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "main.txt"], repo.path()),
        "add main.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main root", "--no-verify"], repo.path()),
        "commit main root",
    );
    let main_tip = out(&run_libra_command(
        &["rev-parse", "refs/heads/main"],
        repo.path(),
    ))
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], repo.path()),
        "switch --orphan orphan",
    );
    fs::write(repo.path().join("orphan.txt"), "orphan root\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "orphan.txt"], repo.path()),
        "add orphan.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "orphan root", "--no-verify"], repo.path()),
        "commit orphan root",
    );
    let orphan_tip = out(&run_libra_command(
        &["rev-parse", "refs/heads/orphan"],
        repo.path(),
    ))
    .trim()
    .to_string();

    (repo, main_tip, orphan_tip)
}

#[test]
fn fast_export_issue1050_root_reset() {
    let repo = create_committed_repo_via_cli();
    let result = run_libra_command(&["fast-export"], repo.path());
    assert_cli_success(&result, "fast-export single root");
    let stream = out(&result);
    let lines: Vec<&str> = stream.lines().collect();
    let commit_idx = lines
        .iter()
        .position(|line| line.starts_with("commit "))
        .unwrap_or_else(|| panic!("expected commit line in stream:\n{stream}"));
    let commit_ref = lines[commit_idx]
        .strip_prefix("commit ")
        .expect("commit line prefix");
    assert!(
        commit_idx > 0 && lines[commit_idx - 1] == format!("reset {commit_ref}"),
        "expected 'reset {commit_ref}' immediately before root commit line, got prev={:?} in:\n{stream}",
        commit_idx.checked_sub(1).map(|i| lines[i])
    );
}

#[test]
fn fast_export_issue1050_multi_root_resets() {
    let (repo, _, _) = repo_with_two_roots_unsigned();
    let result = run_libra_command(&["fast-export", "--all"], repo.path());
    assert_cli_success(&result, "fast-export --all two roots");
    let stream = out(&result);
    let lines: Vec<&str> = stream.lines().collect();

    let mut bare_resets = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(ref_name) = line.strip_prefix("reset ") {
            let next = lines.get(idx + 1).copied().unwrap_or("");
            if !next.starts_with("from ") {
                bare_resets.push((idx, ref_name, next));
            }
        }
    }

    assert_eq!(
        bare_resets.len(),
        2,
        "expected exactly 2 bare reset lines (without from) for two root commits, got {bare_resets:?} in:\n{stream}"
    );
    for (idx, ref_name, next) in bare_resets {
        assert_eq!(
            next,
            format!("commit {ref_name}"),
            "bare reset at line {idx} must immediately precede 'commit {ref_name}', got {next:?}"
        );
    }
}

#[test]
fn fast_export_issue1050_multi_root_git_import() {
    let (repo, main_tip, orphan_tip) = repo_with_two_roots_unsigned();
    let export = run_libra_command(&["fast-export", "--all"], repo.path());
    assert_cli_success(&export, "fast-export --all");
    let stream = out(&export);

    let git_repo = tempdir().unwrap();
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(git_repo.path())
        .output()
        .expect("system git must be available for fast_export_issue1050_multi_root_git_import");
    assert!(
        init.status.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let mut child = Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(git_repo.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn git fast-import");
    child
        .stdin
        .take()
        .expect("git fast-import stdin")
        .write_all(stream.as_bytes())
        .expect("write stream to git fast-import");
    let import = child.wait_with_output().expect("wait for git fast-import");
    assert!(
        import.status.success(),
        "git fast-import failed: {}",
        String::from_utf8_lossy(&import.stderr)
    );

    let git_main = Command::new("git")
        .args(["rev-parse", "refs/heads/main"])
        .current_dir(git_repo.path())
        .output()
        .expect("git rev-parse main");
    assert!(git_main.status.success());
    let git_orphan = Command::new("git")
        .args(["rev-parse", "refs/heads/orphan"])
        .current_dir(git_repo.path())
        .output()
        .expect("git rev-parse orphan");
    assert!(git_orphan.status.success());

    assert_eq!(
        String::from_utf8_lossy(&git_main.stdout).trim(),
        main_tip,
        "git imported main tip must equal source libra main tip"
    );
    assert_eq!(
        String::from_utf8_lossy(&git_orphan.stdout).trim(),
        orphan_tip,
        "git imported orphan tip must equal source libra orphan tip"
    );
}

#[test]
fn fast_export_issue1050_multi_root_round_trip() {
    let (repo, main_tip, orphan_tip) = repo_with_two_roots_unsigned();
    let export = run_libra_command(&["fast-export", "--all"], repo.path());
    assert_cli_success(&export, "fast-export --all");
    let stream = out(&export);

    let dest = tempdir().unwrap();
    init_repo_via_cli(dest.path());
    let import = run_libra_command_with_stdin(&["fast-import"], dest.path(), &stream);
    assert_cli_success(&import, "libra fast-import round-trip");

    let dest_main = out(&run_libra_command(
        &["rev-parse", "refs/heads/main"],
        dest.path(),
    ))
    .trim()
    .to_string();
    let dest_orphan = out(&run_libra_command(
        &["rev-parse", "refs/heads/orphan"],
        dest.path(),
    ))
    .trim()
    .to_string();

    assert_eq!(
        dest_main, main_tip,
        "libra imported main tip must equal source main tip"
    );
    assert_eq!(
        dest_orphan, orphan_tip,
        "libra imported orphan tip must equal source orphan tip"
    );
}
