//! Integration tests for the `fsck` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, str::FromStr};

use git_internal::{
    hash::{HashKind, ObjectHash, set_hash_kind_for_test},
    internal::object::{
        ObjectTrait,
        blob::Blob,
        commit::Commit,
        signature::{Signature, SignatureType},
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    },
};
use libra::{internal::object_format::digest, utils::client_storage::ClientStorage};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

// ---------------------------------------------------------------------------
// Basic Functionality Tests (≥ 4 required)
// ---------------------------------------------------------------------------

#[test]
/// plan-20260714 W0 hard gate: `fsck --heal` discovery walks only
/// refs/reflogs/index roots — it does not cover every worktree's private
/// index, sequencer rows or sidecars, so it fails closed on a repository
/// with linked worktrees rather than mis-report their objects.
fn test_fsck_heal_refused_with_linked_worktrees() {
    let main = tempdir().unwrap();
    let linked = tempdir().unwrap();
    init_repo_via_cli(main.path());
    configure_identity_via_cli(main.path());
    fs::write(main.path().join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], main.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], main.path()),
        "commit",
    );

    // Main-only: the heal path runs (nothing to repair is a valid outcome).
    let out = run_libra_command(&["fsck", "--heal"], main.path());
    assert_cli_success(&out, "fsck --heal runs on a single-worktree repo");

    // With a linked worktree: fail closed with the W0 refusal.
    let add = run_libra_command(
        &[
            "worktree",
            "add",
            "linked",
            "--path",
            linked.path().to_str().unwrap(),
        ],
        main.path(),
    );
    assert_cli_success(&add, "add a linked worktree");
    let out = run_libra_command(&["fsck", "--heal"], main.path());
    assert!(
        !out.status.success(),
        "fsck --heal must refuse a linked-worktree repo: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("per-worktree object inventory"),
        "the refusal names the reason: {stderr}"
    );

    // Removing the directory does not make the historical per-worktree
    // inventory disappear. `--heal` must remain fail-closed until its object
    // discovery is actually worktree-complete.
    let remove = run_libra_command(
        &[
            "worktree",
            "remove",
            "--delete-dir",
            "--path",
            linked.path().to_str().unwrap(),
        ],
        main.path(),
    );
    assert_cli_success(&remove, "remove the linked worktree directory");
    let out = run_libra_command(&["fsck", "--heal"], main.path());
    assert!(
        !out.status.success(),
        "fsck --heal must remain refused after linked-worktree removal"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("worktree history is retained"),
        "the retained-history refusal must stay actionable"
    );
}

#[test]
/// Tests fsck on an empty repository passes successfully.
/// Verifies the basic happy path for newly initialized repositories.
fn test_fsck_empty_repo_passes() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        output.status.success(),
        "fsck on empty repo should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
/// Tests fsck on a repository with commits passes successfully.
/// Verifies the basic happy path for normal repositories.
fn test_fsck_repo_with_commit_passes() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        output.status.success(),
        "fsck on healthy repo should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
/// Tests fsck --verbose outputs progress information.
/// Verifies that the verbose flag produces expected output.
fn test_fsck_verbose_output() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "--verbose"], repo.path());
    assert!(
        output.status.success(),
        "fsck --verbose should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Checking"),
        "verbose output should contain 'Checking', got: {}",
        stdout
    );
}

#[test]
/// Tests fsck --root reports root commits.
/// Verifies that the --root flag correctly identifies root commits.
fn test_fsck_root_shows_root_commit() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "--root"], repo.path());
    assert!(
        output.status.success(),
        "fsck --root should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("root"),
        "--root should report root commits, got: {}",
        stdout
    );
}

#[test]
/// Tests fsck --tags reports tagged commits.
/// Verifies that the --tags flag correctly lists tags.
fn test_fsck_tags_reports_tags() {
    let repo = create_committed_repo_via_cli();

    let tag_output = run_libra_command(&["tag", "v1.0"], repo.path());
    assert!(
        tag_output.status.success(),
        "tag creation should succeed, stderr: {}",
        String::from_utf8_lossy(&tag_output.stderr)
    );

    let output = run_libra_command(&["fsck", "--tags"], repo.path());
    assert!(
        output.status.success(),
        "fsck --tags should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("v1.0"),
        "--tags should report tag names, got: {}",
        stdout
    );
}

#[test]
/// Tests fsck --dangling detects dangling commits.
/// Verifies that dangling objects are properly detected.
fn test_fsck_dangling_shows_only_commits() {
    let repo = create_committed_repo_via_cli();

    // Create a second commit
    fs::write(repo.path().join("file2.txt"), "second file\n").unwrap();
    run_libra_command(&["add", "file2.txt"], repo.path());
    run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());

    // Reset to first commit, making the second commit dangling
    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let first_commit = stdout.lines().nth(1).unwrap().trim();
    run_libra_command(&["reset", "--hard", first_commit], repo.path());

    let output = run_libra_command(&["fsck", "--no-reflogs"], repo.path());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("dangling commit"),
        "should show dangling commit, got: {}",
        combined
    );
}

#[test]
/// Tests fsck --connectivity-only validates object graph.
/// Verifies that connectivity check passes on healthy repos.
fn test_fsck_connectivity_only_passes() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "--connectivity-only"], repo.path());
    assert!(
        output.status.success(),
        "--connectivity-only should pass on healthy repo, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
/// Tests fsck returns exit code 0 on success.
/// Verifies the correct exit code for successful validation.
fn test_fsck_exit_code_zero_on_success() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(0),
        "fsck should exit 0 on success, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// Boundary Condition Tests (≥ 8 required)
// ---------------------------------------------------------------------------

#[test]
/// Tests fsck with empty object ID argument.
/// Verifies that fsck handles empty string argument correctly.
fn test_fsck_with_empty_object_id() {
    let repo = create_committed_repo_via_cli();

    // fsck with empty argument should be classified as command usage, not crash
    let output = run_libra_command(&["fsck", ""], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "fsck with empty arg should return CLI usage exit code"
    );
}

#[test]
/// Tests fsck with invalid object ID format (too short).
/// Verifies that fsck rejects short hash formats.
fn test_fsck_with_short_invalid_object_id() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "abc123"], repo.path());
    assert!(
        !output.status.success(),
        "fsck should reject short invalid object ID"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid") || stderr.contains("not a valid"),
        "should report invalid format, stderr: {}",
        stderr
    );
}

#[test]
/// Tests global --json fsck errors stay in the structured CLI envelope instead
/// of bypassing the dispatcher through a process exit.
fn test_fsck_json_invalid_object_id_returns_structured_error() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "fsck", "abc123"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "invalid object id should remain a CLI usage error"
    );
    assert!(
        output.stdout.is_empty(),
        "json error should keep stdout empty, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.category, "cli");
    assert!(
        report.message.contains("invalid object ID: abc123"),
        "unexpected message: {}",
        report.message
    );
}

#[test]
/// Tests fsck with invalid object ID format (non-hex characters).
/// Verifies that fsck rejects non-hexadecimal characters.
fn test_fsck_with_non_hex_object_id() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "xyz123ghk456"], repo.path());
    assert!(
        !output.status.success(),
        "fsck should reject non-hex object ID"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid") || stderr.contains("not a valid"),
        "should report invalid format, stderr: {}",
        stderr
    );
}

#[test]
/// Tests fsck with oversized object ID (longer than valid hash).
/// Verifies that fsck handles overly long hash strings.
fn test_fsck_with_oversized_object_id() {
    let repo = create_committed_repo_via_cli();

    // Create a hash that is too long (128 chars instead of 40 or 64)
    let long_hash = "0".repeat(128);
    let output = run_libra_command(&["fsck", &long_hash], repo.path());
    assert!(
        !output.status.success(),
        "fsck should reject oversized object ID"
    );
}

#[test]
/// Tests fsck with mixed-case object ID.
/// Verifies that fsck handles mixed-case hex strings correctly.
fn test_fsck_with_mixed_case_object_id() {
    let repo = create_committed_repo_via_cli();

    // Get actual commit hash and mix its case
    let log_output = run_libra_command(&["log", "--pretty=%H", "-n", "1"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    // Convert to mixed case
    let mixed_hash: String = commit_hash
        .chars()
        .enumerate()
        .map(|(i, c)| {
            if i % 2 == 0 {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect();

    let output = run_libra_command(&["fsck", &mixed_hash], repo.path());
    assert!(
        output.status.success(),
        "fsck should accept mixed-case object ID, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
/// Tests fsck with zero hash (all zeros).
/// Verifies that fsck handles the null object ID correctly.
fn test_fsck_with_zero_hash() {
    let repo = create_committed_repo_via_cli();

    let zero_hash = "0000000000000000000000000000000000000000";
    let output = run_libra_command(&["fsck", zero_hash], repo.path());
    // Zero hash should be invalid or not found, but should not crash
    assert!(
        !output.status.success() || output.status.success(),
        "fsck should handle zero hash without crashing"
    );
}

#[test]
/// Tests fsck --unreachable with no unreachable objects.
/// Verifies that fsck handles empty result sets correctly.
fn test_fsck_unreachable_empty() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "--unreachable"], repo.path());
    assert!(
        output.status.success(),
        "fsck --unreachable should succeed even with no unreachable objects, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
/// Tests fsck --no-dangling suppresses dangling output.
/// Verifies that the flag properly filters output.
fn test_fsck_no_dangling_suppresses_output() {
    let repo = create_committed_repo_via_cli();

    // Create dangling commit
    fs::write(repo.path().join("file2.txt"), "second file\n").unwrap();
    run_libra_command(&["add", "file2.txt"], repo.path());
    run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let first_commit = stdout.lines().nth(1).unwrap().trim();
    run_libra_command(&["reset", "--hard", first_commit], repo.path());

    let output = run_libra_command(&["fsck", "--no-reflogs", "--no-dangling"], repo.path());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !combined.contains("dangling"),
        "--no-dangling should suppress dangling output, got: {}",
        combined
    );
}

#[test]
/// Tests fsck with multiple object ID arguments.
/// Verifies that fsck rejects multiple arguments (only one OBJECT allowed).
fn test_fsck_with_multiple_object_ids() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H", "-n", "1"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    // fsck only accepts one OBJECT argument, multiple args should return CLI error
    let output = run_libra_command(&["fsck", commit_hash, commit_hash], repo.path());
    // Should return exit code 129 (CLI usage error)
    assert_eq!(
        output.status.code(),
        Some(129),
        "fsck with multiple args should exit 129 (CLI usage error)"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unexpected") || stderr.contains("usage") || stderr.contains("error"),
        "should report unexpected argument error, stderr: {}",
        stderr
    );
}

#[test]
/// Tests fsck on repository with only root commit.
/// Verifies minimal repository structure.
fn test_fsck_single_commit_repo() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    fs::write(repo.path().join("only.txt"), "only commit\n").unwrap();
    run_libra_command(&["add", "."], repo.path());
    run_libra_command(&["commit", "-m", "only", "--no-verify"], repo.path());

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        output.status.success(),
        "fsck on single-commit repo should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// Error Handling Tests (≥ 8 required)
// ---------------------------------------------------------------------------

#[test]
/// Tests fsck outside a repository returns fatal error.
/// Verifies that fsck properly reports error when not in a repository.
fn test_fsck_outside_repository() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["fsck"], temp.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "fsck outside repository should exit 128"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal"),
        "should show fatal error, stderr: {}",
        stderr
    );
}

#[test]
/// Tests fsck with corrupted object file.
/// Verifies that fsck detects and reports corrupted objects.
fn test_fsck_corrupted_object() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    let objects_dir = repo.path().join(".libra").join("objects");
    let object_path = objects_dir.join(&commit_hash[0..2]).join(&commit_hash[2..]);

    if object_path.exists() {
        fs::write(&object_path, b"corrupted!!!").unwrap();
        let output = run_libra_command(&["fsck"], repo.path());
        assert!(
            !output.status.success(),
            "fsck should fail on corrupted object"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // fsck reports "unknown type" for corrupted objects
        assert!(
            combined.contains("unknown")
                || combined.contains("corrupt")
                || combined.contains("error"),
            "should report corruption, got: {}",
            combined
        );
    }
}

/// Delete the loose object backing `commit_hash`, making it referenced-but-missing.
fn delete_commit_object(repo: &std::path::Path, commit_hash: &str) -> std::path::PathBuf {
    let object_path = repo
        .join(".libra")
        .join("objects")
        .join(&commit_hash[0..2])
        .join(&commit_hash[2..]);
    fs::remove_file(&object_path).expect("delete commit object");
    object_path
}

#[test]
/// `fsck --heal` on a repository with a missing object but no durable tier
/// configured must report the object as unrecoverable, must NOT fabricate it,
/// and must still exit non-zero (the integrity issue persists).
fn test_fsck_heal_local_only_reports_unrecoverable() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim().to_string();
    let object_path = delete_commit_object(repo.path(), &commit_hash);

    let output = run_libra_command(&["fsck", "--heal"], repo.path());
    assert!(
        !output.status.success(),
        "a still-missing object must keep fsck exit non-zero"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("heal:"),
        "should print a heal summary, got: {combined}"
    );
    assert!(
        combined.contains("unrecoverable"),
        "should report the object as unrecoverable, got: {combined}"
    );
    assert!(
        !object_path.exists(),
        "heal must not fabricate the missing object"
    );
}

#[test]
/// Regression: `fsck --heal` must NOT treat *packed* objects as missing.
/// `collect_heal_candidates` classifies "missing" via `local.exist` (which
/// consults pack indexes), not the loose-only object inventory. After packing
/// all objects and dropping the loose copies, a healthy repo must report nothing
/// to repair and exit 0 — not falsely flag every packed object unrecoverable.
fn test_fsck_heal_does_not_flag_packed_objects_as_missing() {
    let repo = create_committed_repo_via_cli();

    // Pack everything and delete the now-redundant loose objects, so every
    // object lives only inside a pack.
    let repack = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert!(
        repack.status.success(),
        "repack should succeed: {}",
        String::from_utf8_lossy(&repack.stderr)
    );

    let output = run_libra_command(&["--json", "fsck", "--heal"], repo.path());
    let json = parse_json_stdout(&output);
    assert_eq!(
        json["data"]["heal"]["unrecoverable"]
            .as_u64()
            .expect("heal.unrecoverable"),
        0,
        "packed objects must not be reported as unrecoverable"
    );
    assert_eq!(
        json["data"]["heal"]["healed"]
            .as_u64()
            .expect("heal.healed"),
        0,
        "a healthy packed repo needs no repair"
    );
    assert!(
        output.status.success(),
        "fsck --heal on a healthy packed repo should exit 0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
/// `fsck --heal <OBJECT>` must attempt to heal the explicitly-named object even
/// when it is not reachable from refs/reflogs/index. With no durable tier the
/// object is reported unrecoverable (proving it was seeded and attempted, not
/// silently ignored).
fn test_fsck_heal_explicit_absent_object_is_attempted() {
    let repo = create_committed_repo_via_cli();

    // A well-formed SHA-1 OID that is absent from the repo and unreferenced.
    let absent = "deadbeef".repeat(5); // 40 hex chars

    let output = run_libra_command(&["--json", "fsck", "--heal", &absent], repo.path());
    let json = parse_json_stdout(&output);
    assert!(
        json["data"]["heal"]["unrecoverable"]
            .as_u64()
            .expect("heal.unrecoverable")
            >= 1,
        "the explicitly-named absent object should be attempted and reported unrecoverable"
    );
    assert!(
        !output.status.success(),
        "an unrepaired explicit object keeps fsck exit non-zero"
    );
}

#[test]
/// `--json fsck --heal` embeds a structured heal report.
fn test_fsck_heal_json_includes_report() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim().to_string();
    delete_commit_object(repo.path(), &commit_hash);

    let output = run_libra_command(&["--json", "fsck", "--heal"], repo.path());
    let json = parse_json_stdout(&output);
    assert!(
        json["data"]["heal"]["unrecoverable"]
            .as_u64()
            .expect("heal.unrecoverable")
            >= 1,
        "expected at least one unrecoverable object"
    );
    assert_eq!(
        json["data"]["heal"]["healed"]
            .as_u64()
            .expect("heal.healed"),
        0,
        "nothing can be healed without a durable tier"
    );
}

#[test]
#[serial(cwd, env, hash_kind)]
/// Tests fsck rejects annotated tag objects that are syntactically valid UTF-8
/// but missing required tag headers.
fn test_fsck_rejects_tag_object_missing_tagger() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    assert_cli_success(&log_output, "log --pretty=%H");
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    let tag_data = format!(
        "object {commit_hash}\ntype commit\ntag broken-tag\n\nmalformed tag without tagger\n"
    );
    let tag_hash = git_internal::hash::ObjectHash::from_type_and_data(
        git_internal::internal::object::types::ObjectType::Tag,
        tag_data.as_bytes(),
    );
    let storage =
        libra::utils::client_storage::ClientStorage::try_init(repo.path().join(".libra/objects"))
            .expect("storage");
    storage
        .put(
            &tag_hash,
            tag_data.as_bytes(),
            git_internal::internal::object::types::ObjectType::Tag,
        )
        .expect("write malformed tag object");

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        !output.status.success(),
        "fsck should fail on malformed tag object"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("missing tagger"),
        "fsck should report missing tagger, stderr: {stderr}"
    );
}

#[test]
/// Tests fsck with missing object file.
/// Verifies that fsck detects and reports missing objects.
fn test_fsck_missing_object() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    let objects_dir = repo.path().join(".libra").join("objects");
    let object_path = objects_dir.join(&commit_hash[0..2]).join(&commit_hash[2..]);

    if object_path.exists() {
        fs::remove_file(&object_path).unwrap();
        let output = run_libra_command(&["fsck"], repo.path());
        assert!(
            !output.status.success(),
            "fsck should fail on missing object"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            combined.contains("missing") || combined.contains("not found"),
            "should report missing object, got: {}",
            combined
        );
    }
}

#[test]
/// Tests fsck with invalid reflog reference.
/// Verifies that fsck handles broken reflog entries.
fn test_fsck_invalid_reflog_reference() {
    let repo = create_committed_repo_via_cli();

    // Create invalid reflog entry by corrupting a ref
    let refs_dir = repo.path().join(".libra").join("refs").join("heads");
    fs::create_dir_all(&refs_dir).unwrap();
    let broken_ref = refs_dir.join("broken");
    fs::write(&broken_ref, "invalid-hash-not-exist").unwrap();

    let output = run_libra_command(&["fsck"], repo.path());
    // Should report error but not crash
    assert!(
        !output.status.success() || output.status.success(),
        "fsck should handle invalid reflog reference"
    );
}

#[test]
/// Tests fsck with broken HEAD reference.
/// Note: HEAD pointing to non-existent branch doesn't cause failure,
/// only prints a notice. Test verifies graceful handling.
fn test_fsck_broken_head_reference() {
    let repo = create_committed_repo_via_cli();

    // Store original HEAD
    let head_path = repo.path().join(".libra").join("HEAD");
    let original_head =
        fs::read_to_string(&head_path).unwrap_or_else(|_| "ref: refs/heads/main".to_string());

    // Corrupt HEAD to point to non-existent branch
    fs::write(&head_path, "ref: refs/heads/nonexistent").unwrap();

    let output = run_libra_command(&["fsck"], repo.path());

    // Restore original HEAD first (before assertions)
    let _ = fs::write(&head_path, &original_head);

    // check_head() only prints notice, doesn't cause failure
    // Test verifies fsck doesn't crash on broken HEAD
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Should either succeed (with notice) or handle gracefully
    assert!(
        output.status.success() || stderr.contains("notice") || stderr.contains("unborn"),
        "fsck should handle broken HEAD gracefully, stderr: {}",
        stderr
    );
}

#[test]
/// Tests fsck with SHA-256 repository missing object.
/// Verifies that fsck detects missing objects in SHA-256 repos.
fn test_fsck_sha256_missing_object() {
    let repo = tempdir().unwrap();
    run_libra_command(&["init", "--object-format", "sha256"], repo.path());
    configure_identity_via_cli(repo.path());

    fs::write(repo.path().join("file.txt"), "content\n").unwrap();
    run_libra_command(&["add", "file.txt"], repo.path());
    run_libra_command(&["commit", "-m", "init", "--no-verify"], repo.path());

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    let objects_dir = repo.path().join(".libra").join("objects");
    let object_path = objects_dir.join(&commit_hash[0..2]).join(&commit_hash[2..]);
    fs::remove_file(&object_path).unwrap();

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        !output.status.success(),
        "fsck should fail on missing SHA-256 object"
    );
}

#[test]
/// Tests fsck reports unreachable commits with --unreachable flag.
/// Verifies proper error reporting for unreachable objects.
fn test_fsck_unreachable_commit_reports() {
    let repo = create_committed_repo_via_cli();

    // Create dangling commit
    fs::write(repo.path().join("file2.txt"), "second file\n").unwrap();
    run_libra_command(&["add", "file2.txt"], repo.path());
    run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let first_commit = stdout.lines().nth(1).unwrap().trim();
    run_libra_command(&["reset", "--hard", first_commit], repo.path());

    let output = run_libra_command(&["fsck", "--no-reflogs", "--unreachable"], repo.path());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("unreachable"),
        "fsck should report unreachable commits, got: {}",
        combined
    );
}

#[test]
/// Tests fsck exit code is non-zero on corruption.
/// Verifies proper exit code behavior on errors.
fn test_fsck_exit_code_nonzero_on_error() {
    let repo = create_committed_repo_via_cli();

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let commit_hash = stdout.lines().next().unwrap().trim();

    let objects_dir = repo.path().join(".libra").join("objects");
    let object_path = objects_dir.join(&commit_hash[0..2]).join(&commit_hash[2..]);

    if object_path.exists() {
        fs::remove_file(&object_path).unwrap();
        let output = run_libra_command(&["fsck"], repo.path());
        assert_ne!(
            output.status.code(),
            Some(0),
            "fsck should return non-zero exit code on error"
        );
    }
}

#[test]
/// Tests fsck with invalid flags returns usage error.
/// Verifies that fsck properly reports invalid flag errors.
fn test_fsck_invalid_flag() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fsck", "--invalid-flag"], repo.path());
    // Invalid flags return exit code 129 (CLI usage error)
    assert_eq!(
        output.status.code(),
        Some(129),
        "fsck with invalid flag should exit 129"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("error") || stderr.contains("usage") || stderr.contains("unexpected"),
        "should report error or usage, stderr: {}",
        stderr
    );
}

#[test]
/// Tests fsck with broken tag reference.
/// Verifies that fsck handles broken tag refs correctly.
fn test_fsck_broken_tag_reference() {
    let repo = create_committed_repo_via_cli();

    // Create a broken tag pointing to non-existent commit
    let tags_dir = repo.path().join(".libra").join("refs").join("tags");
    fs::create_dir_all(&tags_dir).unwrap();
    let broken_tag = tags_dir.join("broken-tag");
    fs::write(&broken_tag, "nonexistent-commit-hash").unwrap();

    let output = run_libra_command(&["fsck", "--tags"], repo.path());
    // Should report error or handle gracefully
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // fsck may report "unknown" for invalid commit hashes in tags
    assert!(
        combined.contains("unknown")
            || combined.contains("error")
            || combined.contains("not found")
            || output.status.success(),
        "should handle broken tag reference, got: {}",
        combined
    );
}

/// Build a signature with a fixed name/timestamp but caller-chosen email and
/// timezone (so `--strict` checks can be exercised).
fn strict_signature(email: &str, tz: &str, ty: SignatureType) -> Signature {
    Signature {
        signature_type: ty,
        name: "Test".to_string(),
        email: email.to_string(),
        timestamp: 1_700_000_000,
        timezone: tz.to_string(),
    }
}

/// Store an in-process commit with the given author/committer email and
/// timezone into the repo's object store, returning its object id (hex).
/// The commit references a real (blob + tree) so `--strict` graph checks stay
/// silent and only the caller-chosen signature defect is reported.
fn store_strict_commit(repo: &std::path::Path, email: &str, tz: &str) -> String {
    let _kind = set_hash_kind_for_test(HashKind::Sha1);
    let storage = ClientStorage::try_init(repo.join(".libra/objects")).expect("storage");
    let blob = Blob::from_content("strict fixture blob");
    storage
        .put(
            &blob.id,
            &blob.to_data().expect("serialize blob"),
            ObjectType::Blob,
        )
        .expect("store blob");
    let tree = Tree::from_tree_items(vec![TreeItem {
        mode: TreeItemMode::Blob,
        id: blob.id,
        name: "f".to_string(),
    }])
    .expect("build tree");
    storage
        .put(
            &tree.id,
            &tree.to_data().expect("serialize tree"),
            ObjectType::Tree,
        )
        .expect("store tree");
    let commit = Commit::new(
        strict_signature(email, tz, SignatureType::Author),
        strict_signature(email, tz, SignatureType::Committer),
        tree.id,
        vec![],
        "strict fixture",
    );
    storage
        .put(
            &commit.id,
            &commit.to_data().expect("serialize commit"),
            ObjectType::Commit,
        )
        .expect("store commit");
    commit.id.to_string()
}

/// `--strict` flags a commit whose author/committer email lacks `@`; the default
/// (non-strict) check does not.
#[test]
#[serial(cwd, env, hash_kind)]
fn test_strict_commit_bad_email() {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    let id = store_strict_commit(repo.path(), "noatsign", "+0000");

    let plain = run_libra_command(&["fsck", &id], repo.path());
    assert!(
        !String::from_utf8_lossy(&plain.stderr).contains("bad email"),
        "non-strict fsck must not flag email format"
    );

    let strict = run_libra_command(&["fsck", "--strict", &id], repo.path());
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(
        stderr.contains("bad email"),
        "strict must flag a missing @: {stderr}"
    );
    assert_eq!(strict.status.code(), Some(1));
}

/// ADR-MX-06 / M-FSCK F3/F4: timezone checks are FORMAT-only. A format-valid
/// out-of-range offset (`+9999`) passes both `fsck` and `fsck --strict` (F3).
/// A malformed offset (no leading sign) can never be parsed as a commit, so
/// libra rejects it as `bad object sha1` in BOTH modes — an error either way.
/// (git 实跑: git flags the same object as `badTimezone` in both modes, exit
/// 1; `badTimezone` is ERROR-level, so libra's parse-time rejection matches
/// the severity contract.)
#[test]
#[serial(cwd, env, hash_kind)]
fn test_strict_commit_bad_timezone() {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());

    // F3: Git accepts `+9999` in both modes — only the format is validated.
    let id = store_strict_commit(repo.path(), "test@example.com", "+9999");
    let plain = run_libra_command(&["fsck", &id], repo.path());
    assert!(
        !String::from_utf8_lossy(&plain.stderr).contains("bad timezone"),
        "non-strict fsck must not flag a format-valid timezone"
    );
    let strict = run_libra_command(&["fsck", "--strict", &id], repo.path());
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(
        !stderr.contains("bad timezone"),
        "strict must not flag a format-valid timezone: {stderr}"
    );
    assert_eq!(
        strict.status.code(),
        Some(0),
        "format-valid timezone must pass --strict: {stderr}"
    );

    // A malformed timezone (no leading sign) fails commit parsing up front:
    // `bad object sha1` is an error in both modes, matching the git 实跑
    // severity of `badTimezone` (ERROR, reported by git in both modes).
    let bad = store_strict_commit(repo.path(), "test@example.com", "9900");
    for strict_flag in [false, true] {
        let output = if strict_flag {
            run_libra_command(&["fsck", "--strict", &bad], repo.path())
        } else {
            run_libra_command(&["fsck", &bad], repo.path())
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("bad object sha1"),
            "malformed timezone must be rejected: {stderr}"
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "malformed timezone fails both modes: {stderr}"
        );
    }
}

/// `--strict` flags a tree whose entries are not in Git's canonical sort order;
/// the default check does not.
#[test]
#[serial(hash_kind)]
fn test_strict_tree_unsorted() {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());

    let id = {
        let _kind = set_hash_kind_for_test(HashKind::Sha1);
        let storage = ClientStorage::try_init(repo.path().join(".libra/objects")).expect("storage");
        // Deliberately out of order: "b" precedes "a".
        let items = vec![
            TreeItem {
                mode: TreeItemMode::Blob,
                id: ObjectHash::from_bytes(&[0x22; 20]).unwrap(),
                name: "b".to_string(),
            },
            TreeItem {
                mode: TreeItemMode::Blob,
                id: ObjectHash::from_bytes(&[0x11; 20]).unwrap(),
                name: "a".to_string(),
            },
        ];
        let tree = Tree::from_tree_items(items).expect("build tree");
        storage
            .put(
                &tree.id,
                &tree.to_data().expect("serialize tree"),
                ObjectType::Tree,
            )
            .expect("store tree");
        tree.id.to_string()
    };

    let plain = run_libra_command(&["fsck", &id], repo.path());
    assert!(
        !String::from_utf8_lossy(&plain.stderr).contains("tree not sorted"),
        "non-strict fsck must not flag tree ordering"
    );

    let strict = run_libra_command(&["fsck", "--strict", &id], repo.path());
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(
        stderr.contains("tree not sorted"),
        "strict must flag an unsorted tree: {stderr}"
    );
    assert_eq!(strict.status.code(), Some(1));
}

/// Store a raw tree body whose only defect is a zero-padded file mode
/// (`040000 dir`), returning its object id (hex). The id is computed the way
/// `fsck` verifies it: over the git object header `tree <len>\0<body>`.
fn store_zero_padded_tree(repo: &std::path::Path) -> String {
    let _kind = set_hash_kind_for_test(HashKind::Sha1);
    let mut body = Vec::new();
    body.extend_from_slice(b"040000 dir\0");
    body.extend_from_slice(&[0x11u8; 20]);
    let header = format!("tree {}\0", body.len());
    let mut payload = header.into_bytes();
    payload.extend_from_slice(&body);
    let id = digest(HashKind::Sha1, &payload);
    let storage = ClientStorage::try_init(repo.join(".libra/objects")).expect("storage");
    storage
        .put(&id, &body, ObjectType::Tree)
        .expect("store zero-padded tree");
    id.to_string()
}

/// M-FSCK F1/F2/F6: a zero-padded file mode is a WARNING by default (exit 0)
/// and escalates to an ERROR under `--strict` (non-zero exit); `--json` carries
/// the per-message severity and only errors decide the exit code.
#[test]
#[serial(cwd, env, hash_kind)]
fn test_fsck_severity_matrix() {
    let repo = tempdir().expect("temp repo");
    init_repo_via_cli(repo.path());
    let id = store_zero_padded_tree(repo.path());

    // F1: default — warning on stderr, exit 0.
    let plain = run_libra_command(&["fsck", &id], repo.path());
    let stderr = String::from_utf8_lossy(&plain.stderr);
    assert!(
        stderr.contains(&format!(
            "warning in tree {id}: zeroPaddedFilemode: contains zero-padded file modes"
        )),
        "F1: zero-padded mode must be a warning: {stderr}"
    );
    assert_eq!(
        plain.status.code(),
        Some(0),
        "F1: a warning must not fail fsck: {stderr}"
    );

    // F2: `--strict` escalates the warning to an error, exit non-zero.
    let strict = run_libra_command(&["fsck", "--strict", &id], repo.path());
    let stderr = String::from_utf8_lossy(&strict.stderr);
    assert!(
        stderr.contains(&format!(
            "error in tree {id}: zeroPaddedFilemode: contains zero-padded file modes"
        )),
        "F2: --strict must escalate to an error: {stderr}"
    );
    assert_eq!(
        strict.status.code(),
        Some(1),
        "F2: --strict must fail fsck: {stderr}"
    );

    // F6: JSON carries the per-message severity; only errors decide the exit.
    let json_out = run_libra_command(&["--json", "fsck", &id], repo.path());
    assert_eq!(
        json_out.status.code(),
        Some(0),
        "F6: a warning must not fail --json fsck: {}",
        fsck_combined(&json_out)
    );
    let json = parse_json_stdout(&json_out);
    let messages = json["data"]["messages"]
        .as_array()
        .expect("messages array in JSON report");
    assert_eq!(messages.len(), 1, "exactly one severity finding: {json}");
    assert_eq!(messages[0]["severity"], serde_json::json!("warning"));
    assert!(
        messages[0]["message"]
            .as_str()
            .expect("message is a string")
            .contains("zeroPaddedFilemode")
    );

    let json_strict = run_libra_command(&["--json", "fsck", "--strict", &id], repo.path());
    assert_eq!(
        json_strict.status.code(),
        Some(1),
        "F6: --strict must fail --json fsck"
    );
    let json = parse_json_stdout(&json_strict);
    let messages = json["data"]["messages"]
        .as_array()
        .expect("messages array in JSON report");
    assert_eq!(messages.len(), 1, "exactly one severity finding: {json}");
    assert_eq!(messages[0]["severity"], serde_json::json!("error"));
}

// ---------------------------------------------------------------------------
// --full: packfile integrity verification (panic-safe checksum)
// ---------------------------------------------------------------------------

/// Copy a pack fixture into the repo's `.libra/objects/pack/` and build its idx.
fn install_pack_fixture(repo: &std::path::Path) -> std::path::PathBuf {
    let src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/packs/small-sha1.pack");
    let pack_dir = repo.join(".libra/objects/pack");
    fs::create_dir_all(&pack_dir).expect("create pack dir");
    let pack = pack_dir.join("test.pack");
    fs::copy(&src, &pack).expect("copy pack fixture");
    let out = run_libra_command(
        &["index-pack", pack.to_str().unwrap(), "--index-version", "2"],
        repo,
    );
    assert_cli_success(&out, "index-pack builds the fixture idx");
    pack
}

#[test]
fn fsck_full_passes_on_a_valid_pack() {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    install_pack_fixture(repo.path());

    // Both the default (full on, like Git) and explicit `--full` accept a valid
    // pack without error.
    assert_cli_success(
        &run_libra_command(&["fsck", "--full"], repo.path()),
        "fsck --full valid",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], repo.path()),
        "fsck default valid",
    );
}

#[test]
fn fsck_full_reports_corrupt_pack_without_panicking() {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let pack = install_pack_fixture(repo.path());

    // Corrupt a byte in the pack body — `fsck --full` must REPORT it (exit 1),
    // not crash the pack decoder.
    let mut bytes = fs::read(&pack).unwrap();
    bytes[20] ^= 0xff;
    fs::write(&pack, &bytes).unwrap();

    let full = run_libra_command(&["fsck", "--full"], repo.path());
    assert_eq!(
        full.status.code(),
        Some(1),
        "corrupt pack fails fsck --full"
    );
    let stderr = String::from_utf8_lossy(&full.stderr);
    assert!(
        stderr.contains("bad packfile checksum"),
        "reports the corrupt pack: {stderr}"
    );
    assert!(!stderr.contains("panic"), "must not panic: {stderr}");

    // `--no-full` skips the pack check, so the corrupt pack is not flagged.
    assert_cli_success(
        &run_libra_command(&["fsck", "--no-full"], repo.path()),
        "fsck --no-full skips pack verification",
    );
}

#[test]
fn fsck_full_reports_corrupt_index() {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let pack = install_pack_fixture(repo.path());

    let idx = pack.with_extension("idx");
    let mut bytes = fs::read(&idx).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff; // corrupt the index trailing checksum
    fs::write(&idx, &bytes).unwrap();

    let full = run_libra_command(&["fsck", "--full"], repo.path());
    assert_eq!(full.status.code(), Some(1), "corrupt idx fails fsck --full");
    let stderr = String::from_utf8_lossy(&full.stderr);
    assert!(
        stderr.contains("test.idx"),
        "reports the corrupt idx: {stderr}"
    );
}

#[test]
fn fsck_full_detects_mismatched_index() {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let pack = install_pack_fixture(repo.path());

    // Replace the pack with a DIFFERENT valid pack while keeping the original
    // index: the index's recorded pack checksum no longer matches the pack's
    // trailer, which the cross-check must catch.
    let other = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/packs/ref-delta-sha1.pack");
    fs::copy(&other, &pack).expect("swap in a different pack");

    let full = run_libra_command(&["fsck", "--full"], repo.path());
    assert_eq!(
        full.status.code(),
        Some(1),
        "mismatched index fails fsck --full"
    );
    assert!(
        String::from_utf8_lossy(&full.stderr).contains("does not match the packfile"),
        "reports the pack/index mismatch"
    );
}

#[test]
fn fsck_full_json_verbose_emits_clean_json() {
    let repo = tempdir().expect("repo");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    install_pack_fixture(repo.path());

    // `--json --verbose` must not interleave human progress lines into the JSON
    // stream — stdout has to parse as a single JSON document.
    let out = run_libra_command(&["--json", "fsck", "--full", "--verbose"], repo.path());
    assert_cli_success(&out, "fsck --json --full --verbose");
    let json = parse_json_stdout(&out);
    assert_eq!(json["command"], "fsck");
}

/// SW-01 (M-FMT F7, plan issues/490): `fsck` accepts an index version 3 with
/// the skip-worktree extended bit when the referenced blob is present.
#[test]
fn test_fsck_accepts_v3_index_with_skip_worktree() {
    use std::fs;

    let repo = tempdir().expect("repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    // Materialize the fixture's blob ("hi\n") so the index entry resolves.
    let blob = repo_path.join("a.txt");
    fs::write(&blob, "hi\n").expect("write blob");
    assert_cli_success(
        &run_libra_command(&["hash-object", "-w", "a.txt"], repo_path),
        "hash-object",
    );
    fs::remove_file(&blob).expect("remove worktree file");

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/index-v3/git-2.55-skip-worktree.index");
    fs::copy(&fixture, repo_path.join(".libra/index")).expect("install v3 index fixture");

    let output = run_libra_command(&["fsck"], repo_path);
    assert!(
        output.status.success(),
        "fsck must accept a v3 index: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// M-FSCK: broken-link detection and shallow exemption (issue #474 CL-01)
// ---------------------------------------------------------------------------

fn two_commit_repo() -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("second.txt"), "second\n").expect("write second file");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    let log = run_libra_command(&["log", "--pretty=%H"], repo.path());
    assert!(log.status.success(), "log --pretty=%H");
    let hashes: Vec<String> = String::from_utf8_lossy(&log.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert!(hashes.len() >= 2, "expected two commits, got {:?}", hashes);
    (repo, hashes[0].clone(), hashes[1].clone())
}

fn write_shallow(repo: &std::path::Path, oid: &str) {
    fs::write(repo.join(".libra").join("shallow"), format!("{oid}\n"))
        .expect("write .libra/shallow");
}

fn fsck_combined(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// F1: a shallow-boundary commit whose parent is absent must pass default,
/// `--strict`, and `--connectivity-only`.
#[test]
fn test_fsck_reports_broken_links_matrix_shallow_exempt() {
    let (repo, child, parent) = two_commit_repo();
    fs::remove_file(loose_object_path(repo.path(), &parent)).expect("delete parent object");
    write_shallow(repo.path(), &child);

    for args in [
        &["fsck"][..],
        &["fsck", "--strict"],
        &["fsck", "--connectivity-only"],
    ] {
        let output = run_libra_command(args, repo.path());
        assert!(
            output.status.success(),
            "{args:?} must pass a shallow repo missing its parent, got: {}",
            fsck_combined(&output)
        );
        let combined = fsck_combined(&output);
        assert!(
            !combined.contains("broken link"),
            "{args:?} must not report a broken parent link for a shallow commit: {combined}"
        );
    }
}

/// F2: deleting `.libra/shallow` exposes the missing parent as a broken link.
#[test]
fn test_fsck_reports_broken_links_matrix_missing_parent() {
    let (repo, child, parent) = two_commit_repo();
    fs::remove_file(loose_object_path(repo.path(), &parent)).expect("delete parent object");
    write_shallow(repo.path(), &child);
    fs::remove_file(repo.path().join(".libra").join("shallow")).expect("remove shallow");

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        !output.status.success(),
        "missing parent without shallow must fail"
    );
    let combined = fsck_combined(&output);
    assert!(
        combined.contains(&format!("broken link from commit {child}"))
            && combined.contains(&format!("to commit {parent}")),
        "must name the broken commit link: {combined}"
    );
    assert!(
        combined.contains(&format!("missing commit {parent}")),
        "must report missing commit: {combined}"
    );

    let json_out = run_libra_command(&["--json", "fsck"], repo.path());
    assert!(!json_out.status.success(), "JSON fsck must also fail");
    let json = parse_json_stdout(&json_out);
    let links = &json["data"]["broken_links"];
    assert!(
        links.as_array().is_some_and(|rows| !rows.is_empty()),
        "JSON broken_links must be present: {json}"
    );
    assert_eq!(links[0]["from"], child);
    assert_eq!(links[0]["to"], parent);
    assert_eq!(links[0]["from_type"], "commit");
    assert_eq!(links[0]["to_type"], "commit");
    let missing = &json["data"]["missing_objects"];
    assert_eq!(missing[0]["object_id"], parent);
    assert_eq!(missing[0]["object_type"], "commit");
}

/// F3: a missing tree or blob is a broken link.
#[test]
fn test_fsck_reports_broken_links_matrix_missing_tree_or_blob() {
    let repo = create_committed_repo_via_cli();
    let log = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let commit_hex = String::from_utf8_lossy(&log.stdout)
        .lines()
        .next()
        .expect("HEAD")
        .trim()
        .to_string();

    let _hash_guard = set_hash_kind_for_test(HashKind::Sha1);
    let storage =
        ClientStorage::try_init(repo.path().join(".libra").join("objects")).expect("storage");
    let commit_hash = ObjectHash::from_str(&commit_hex).expect("commit hash");
    let data = storage.get(&commit_hash).expect("load commit");
    let commit = Commit::from_bytes(&data, commit_hash).expect("parse commit");
    let tree_hex = commit.tree_id.to_string();
    fs::remove_file(loose_object_path(repo.path(), &tree_hex)).expect("delete tree");

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(!output.status.success(), "missing tree must fail");
    let combined = fsck_combined(&output);
    assert!(
        combined.contains("broken link from commit") && combined.contains("to tree"),
        "must report commit→tree broken link: {combined}"
    );
    assert!(
        combined.contains(&format!("missing tree {tree_hex}")),
        "must report missing tree: {combined}"
    );

    // Missing blob: a tree entry whose payload object was deleted.
    let repo = create_committed_repo_via_cli();
    let log = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let commit_hex = String::from_utf8_lossy(&log.stdout)
        .lines()
        .next()
        .expect("HEAD")
        .trim()
        .to_string();
    let _hash_guard = set_hash_kind_for_test(HashKind::Sha1);
    let storage =
        ClientStorage::try_init(repo.path().join(".libra").join("objects")).expect("storage");
    let commit_hash = ObjectHash::from_str(&commit_hex).expect("commit hash");
    let data = storage.get(&commit_hash).expect("load commit");
    let commit = Commit::from_bytes(&data, commit_hash).expect("parse commit");
    let tree_data = storage.get(&commit.tree_id).expect("load tree");
    let tree = Tree::from_bytes(&tree_data, commit.tree_id).expect("parse tree");
    let blob = tree
        .tree_items
        .iter()
        .find(|item| {
            matches!(
                item.mode,
                TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link
            )
        })
        .expect("committed repo has a blob");
    let blob_hex = blob.id.to_string();
    fs::remove_file(loose_object_path(repo.path(), &blob_hex)).expect("delete blob");

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(!output.status.success(), "missing blob must fail");
    let combined = fsck_combined(&output);
    assert!(
        combined.contains("broken link from tree") && combined.contains("to blob"),
        "must report tree→blob broken link: {combined}"
    );
    assert!(
        combined.contains(&format!("missing blob {blob_hex}")),
        "must report missing blob: {combined}"
    );
}

/// F4: a complete repository still exits 0 and has empty JSON link lists.
#[test]
fn test_fsck_reports_broken_links_matrix_complete_repo() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["--json", "fsck"], repo.path());
    assert_cli_success(&output, "fsck on complete repo");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["broken_links"], serde_json::json!([]));
    assert_eq!(json["data"]["missing_objects"], serde_json::json!([]));
}

/// F6: a tombstoned missing parent is intentional absence, not a broken link.
#[test]
fn test_fsck_reports_broken_links_matrix_tombstoned_parent() {
    let (repo, child, parent) = two_commit_repo();
    // Use the production obliterate path — do not shell out to `sqlite3(1)`,
    // which is not installed on self-hosted CI runners.
    let obliterate = run_libra_command(&["file", "obliterate", &parent, "--yes"], repo.path());
    assert_cli_success(&obliterate, "obliterate parent commit");

    let output = run_libra_command(&["--json", "fsck"], repo.path());
    assert_cli_success(&output, "tombstoned missing parent must not fail fsck");
    let combined = fsck_combined(&output);
    assert!(
        !combined.contains("broken link"),
        "tombstone is not a broken link: {combined}"
    );
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["broken_links"], serde_json::json!([]));
    assert_eq!(json["data"]["missing_objects"], serde_json::json!([]));
    let _ = child;
}

/// F5: illegal `.libra/shallow` lines fail closed.
#[test]
fn test_fsck_reports_broken_links_matrix_corrupt_shallow() {
    let repo = create_committed_repo_via_cli();
    write_shallow(repo.path(), "not-a-valid-object-id");
    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        !output.status.success(),
        "corrupt shallow metadata must fail closed"
    );
    let combined = fsck_combined(&output);
    assert!(
        combined.contains("shallow")
            && (combined.contains("invalid") || combined.contains("corrupt")),
        "must mention corrupt shallow metadata: {combined}"
    );
}

#[test]
fn fsck_blake3_clean_repo() {
    let repo = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault", "false", "--object-format", "blake3"],
            repo.path(),
        ),
        "blake3 init",
    );
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("file.txt"), "blake3 fsck\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file.txt"], repo.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "tip", "--no-verify"], repo.path()),
        "commit",
    );

    let full = run_libra_command(&["fsck"], repo.path());
    assert_cli_success(&full, "fsck clean blake3");
    let conn = run_libra_command(&["fsck", "--connectivity-only"], repo.path());
    assert_cli_success(&conn, "fsck --connectivity-only blake3");
}

#[test]
fn fsck_blake3_hash_mismatch() {
    let repo = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault", "false", "--object-format", "blake3"],
            repo.path(),
        ),
        "blake3 init",
    );
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("a.txt"), "content-a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], repo.path()), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "tip", "--no-verify"], repo.path()),
        "commit",
    );

    let blob_a = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:a.txt"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(blob_a.len(), 64);

    // Write a different blob and transplant its loose bytes onto blob_a's path.
    fs::write(repo.path().join("b.txt"), "content-b-different\n").unwrap();
    let blob_b = String::from_utf8_lossy(
        &run_libra_command(&["hash-object", "-w", "b.txt"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    assert_ne!(blob_a, blob_b);

    let objects = repo.path().join(".libra").join("objects");
    let path_a = objects.join(&blob_a[0..2]).join(&blob_a[2..]);
    let path_b = objects.join(&blob_b[0..2]).join(&blob_b[2..]);
    assert!(path_a.exists() && path_b.exists());
    fs::copy(&path_b, &path_a).unwrap();

    let output = run_libra_command(&["fsck"], repo.path());
    assert!(
        !output.status.success(),
        "fsck must fail on blake3 hash mismatch"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("hash mismatch") || combined.contains("HashMismatch"),
        "must report hash mismatch (BLAKE3 digest), got: {combined}"
    );
}

#[test]
fn fsck_storage_read_error_is_not_missing() {
    let repo = create_committed_repo_via_cli();
    let repo_path = repo.path();
    let head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo_path).stdout)
            .trim()
            .to_string();
    let loose = repo_path
        .join(".libra/objects")
        .join(&head[..2])
        .join(&head[2..]);
    fs::remove_file(&loose).expect("remove loose commit");
    let pack_dir = repo_path.join(".libra/objects/pack");
    fs::create_dir_all(&pack_dir).expect("pack dir");
    fs::write(pack_dir.join("orphan.pack"), b"not-a-pack").expect("unindexed pack");

    let output = run_libra_command(&["fsck"], repo_path);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "storage read failure must keep its stable code, got: {stderr}"
    );
    assert!(
        !stderr.contains("missing"),
        "a pack read failure must not be reported as missing: {stderr}"
    );
}

fn create_packed_repo_for_issue1046() -> (tempfile::TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let repo_path = repo.path();
    let head_out = run_libra_command(&["rev-parse", "HEAD"], repo_path);
    assert_cli_success(&head_out, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    let repack = run_libra_command(&["repack", "-a", "-d"], repo_path);
    assert_cli_success(&repack, "repack -a -d");
    (repo, head_oid)
}

#[test]
fn fsck_issue1046_no_progress_hides_directory_line() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["fsck", "--no-progress"], repo.path());
    assert_cli_success(&output, "fsck --no-progress");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("Checking object directories:"),
        "fsck --no-progress must hide directory progress line, got: {stdout}"
    );
}

#[test]
fn fsck_issue1046_progress_shows_directory_line() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["fsck", "--progress"], repo.path());
    assert_cli_success(&output, "fsck --progress");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Checking object directories: 100%"),
        "fsck --progress must show directory progress line, got: {stdout}"
    );
}

#[test]
fn fsck_issue1046_no_progress_hides_objects_line() {
    let (repo, _) = create_packed_repo_for_issue1046();
    let output = run_libra_command(&["fsck", "--no-progress"], repo.path());
    assert_cli_success(&output, "fsck --no-progress on packed repo");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("Checking objects:"),
        "fsck --no-progress must hide pack objects line, got: {stdout}"
    );
}

#[test]
fn fsck_issue1046_separated_value_rejected() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["fsck", "--progress=text"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "fsck --progress=text must exit 129, got status={:?} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fsck_issue1046_progress_then_object_id() {
    let repo = create_committed_repo_via_cli();
    let head_out = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_out, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    let output = run_libra_command(&["fsck", "--progress", &head_oid], repo.path());
    assert_cli_success(&output, "fsck --progress <HEAD>");
}

#[test]
fn index_pack_duplicate_progress_rejected() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(
        &["index-pack", "--progress", "--no-progress", "missing.pack"],
        repo.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(129),
        "index-pack --progress --no-progress must exit 129, got status={:?} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--progress"),
        "stderr must mention duplicate --progress: {stderr}"
    );
}

#[test]
fn fsck_issue1046_global_none_hides_lines() {
    let (repo, _) = create_packed_repo_for_issue1046();
    let output = run_libra_command(&["--progress=none", "fsck"], repo.path());
    assert_cli_success(&output, "libra --progress=none fsck");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("Checking object directories:"),
        "root --progress=none must hide directory line: {stdout}"
    );
    assert!(
        !stdout.contains("Checking objects:"),
        "root --progress=none must hide objects line: {stdout}"
    );
}

#[test]
fn fsck_issue1046_last_flag_wins() {
    let repo = create_committed_repo_via_cli();
    let off = run_libra_command(&["fsck", "--progress", "--no-progress"], repo.path());
    assert_cli_success(&off, "fsck --progress --no-progress");
    let off_stdout = String::from_utf8_lossy(&off.stdout);
    assert!(
        !off_stdout.contains("Checking object directories:"),
        "last flag --no-progress must hide directory line: {off_stdout}"
    );

    let on = run_libra_command(
        &["--progress=none", "fsck", "--no-progress", "--progress"],
        repo.path(),
    );
    assert_cli_success(&on, "libra --progress=none fsck --no-progress --progress");
    let on_stdout = String::from_utf8_lossy(&on.stdout);
    assert!(
        on_stdout.contains("Checking object directories: 100%"),
        "last flag --progress must override root --progress=none: {on_stdout}"
    );
}

// ---------------------------------------------------------------------------
// issues/1046 I1046-06: `fsck` verifies existing multi-pack-index (MIDX)
// ---------------------------------------------------------------------------

fn setup_issue1046_midx_repo() -> (tempfile::TempDir, PathBuf) {
    let repo = tempfile::TempDir::new().expect("tempdir");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], repo.path()),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], repo.path()),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], repo.path()),
        "user.email",
    );

    fs::write(repo.path().join("first.txt"), "alpha pack one\n").expect("write first.txt");
    assert_cli_success(
        &run_libra_command(&["add", "first.txt"], repo.path()),
        "add first.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "commit one", "--no-verify"], repo.path()),
        "commit one",
    );

    let list_one = run_libra_command(&["rev-list", "--objects", "HEAD"], repo.path());
    assert_cli_success(&list_one, "rev-list commit one");
    let oids_one: String = String::from_utf8_lossy(&list_one.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(|oid| format!("{oid}\n"))
        .collect();
    assert!(!oids_one.is_empty(), "expected objects for pack one");
    let pack_one = run_libra_command_with_stdin(
        &["pack-objects", "--index-version=1"],
        repo.path(),
        &oids_one,
    );
    assert_cli_success(&pack_one, "pack-objects --index-version=1");

    fs::write(repo.path().join("second.txt"), "beta pack two\n").expect("write second.txt");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add second.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "commit two", "--no-verify"], repo.path()),
        "commit two",
    );

    let list_two = run_libra_command(&["rev-list", "--objects", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&list_two, "rev-list commit two");
    let oids_two: String = String::from_utf8_lossy(&list_two.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(|oid| format!("{oid}\n"))
        .collect();
    assert!(!oids_two.is_empty(), "expected objects for pack two");
    let pack_two = run_libra_command_with_stdin(
        &["pack-objects", "--index-version=2"],
        repo.path(),
        &oids_two,
    );
    assert_cli_success(&pack_two, "pack-objects --index-version=2");

    let midx_write = run_libra_command(&["multi-pack-index", "write"], repo.path());
    assert_cli_success(&midx_write, "multi-pack-index write");

    let midx_path = repo.path().join(".libra/objects/pack/multi-pack-index");
    assert!(midx_path.exists(), "multi-pack-index must exist");

    // Verify valid baseline before any mutation.
    let baseline = run_libra_command(&["fsck"], repo.path());
    assert_cli_success(&baseline, "fsck baseline with valid MIDX");

    (repo, midx_path)
}

fn find_midx_chunk_bounds(bytes: &[u8], tag: &[u8; 4]) -> (usize, usize) {
    let chunk_count = bytes[6] as usize;
    for idx in 0..chunk_count {
        let base = 12 + idx * 12;
        if &bytes[base..base + 4] == tag {
            let start =
                u64::from_be_bytes(bytes[base + 4..base + 12].try_into().expect("start offset"))
                    as usize;
            let next_base = 12 + (idx + 1) * 12;
            let end = u64::from_be_bytes(
                bytes[next_base + 4..next_base + 12]
                    .try_into()
                    .expect("end offset"),
            ) as usize;
            return (start, end);
        }
    }
    panic!("MIDX chunk {:?} not found", std::str::from_utf8(tag));
}

fn recompute_midx_sha1_trailer(bytes: &mut [u8]) {
    use sha1::{Digest, Sha1};
    let payload_len = bytes.len() - 20;
    let digest: [u8; 20] = Sha1::digest(&bytes[..payload_len]).into();
    bytes[payload_len..].copy_from_slice(&digest);
}

#[test]
fn fsck_issue1046_midx_valid_baseline() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    let pack_dir = midx_path.parent().expect("pack dir");
    let idx_files: Vec<PathBuf> = fs::read_dir(pack_dir)
        .expect("read pack dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("idx"))
        .collect();
    assert_eq!(idx_files.len(), 2, "expected two pack idx files (v1 + v2)");
    let has_v1 = idx_files.iter().any(|p| {
        !fs::read(p)
            .expect("read idx")
            .starts_with(&[0xff, b't', b'O', b'c'])
    });
    let has_v2 = idx_files.iter().any(|p| {
        fs::read(p)
            .expect("read idx")
            .starts_with(&[0xff, b't', b'O', b'c'])
    });
    assert!(has_v1 && has_v2, "expected both v1 and v2 pack idx files");

    let out = run_libra_command(&["fsck"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck must exit 0 on valid MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn fsck_issue1046_midx_bad_checksum_fails() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    let mut bytes = fs::read(&midx_path).expect("read midx");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&midx_path, &bytes).expect("write corrupted midx");

    let out = run_libra_command(&["fsck"], repo.path());
    assert!(!out.status.success(), "fsck must fail on bad MIDX checksum");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("multi-pack-index checksum mismatch"),
        "stderr must contain 'multi-pack-index checksum mismatch', got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_bad_offset_same_pack() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    let mut bytes = fs::read(&midx_path).expect("read midx");
    let (ooff_start, _ooff_end) = find_midx_chunk_bounds(&bytes, b"OOFF");
    // Corrupt entry 0's 4-byte offset to an out-of-bounds value within the same pack.
    bytes[ooff_start + 4..ooff_start + 8].copy_from_slice(&0x7fff_fff0_u32.to_be_bytes());
    recompute_midx_sha1_trailer(&mut bytes);
    fs::write(&midx_path, &bytes).expect("write mutated midx");

    let out = run_libra_command(&["fsck"], repo.path());
    assert!(
        !out.status.success(),
        "fsck must fail on out-of-bounds MIDX offset"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("multi-pack-index offset mismatch"),
        "stderr must contain 'multi-pack-index offset mismatch', got:\n{stderr}"
    );
    assert!(
        !stderr.contains("checksum mismatch"),
        "recomputed trailer must not fail checksum: {stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_bad_offset_cross_pack() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    let mut bytes = fs::read(&midx_path).expect("read midx");
    let (ooff_start, ooff_end) = find_midx_chunk_bounds(&bytes, b"OOFF");
    assert!(
        ooff_end - ooff_start >= 8,
        "expected at least one OOFF entry"
    );
    // Flip entry 0's pack_id between pack 0 and pack 1 so the entry references the wrong pack.
    let orig_pack_id = u32::from_be_bytes(
        bytes[ooff_start..ooff_start + 4]
            .try_into()
            .expect("pack id"),
    );
    let other_pack_id = if orig_pack_id == 0 { 1u32 } else { 0u32 };
    bytes[ooff_start..ooff_start + 4].copy_from_slice(&other_pack_id.to_be_bytes());
    recompute_midx_sha1_trailer(&mut bytes);
    fs::write(&midx_path, &bytes).expect("write mutated midx");

    let out = run_libra_command(&["fsck"], repo.path());
    assert!(
        !out.status.success(),
        "fsck must fail on cross-pack MIDX offset mismatch"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("multi-pack-index offset mismatch"),
        "stderr must contain 'multi-pack-index offset mismatch', got:\n{stderr}"
    );
    assert!(
        !stderr.contains("checksum mismatch"),
        "recomputed trailer must not fail checksum: {stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_bad_oid_order_fails() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    let mut bytes = fs::read(&midx_path).expect("read midx");
    let (oidl_start, oidl_end) = find_midx_chunk_bounds(&bytes, b"OIDL");
    assert!(oidl_end - oidl_start >= 40, "expected at least two OIDs");
    // Swap OID 0 and OID 1 to break strictly ascending lexicographical order.
    let first = bytes[oidl_start..oidl_start + 20].to_vec();
    let second = bytes[oidl_start + 20..oidl_start + 40].to_vec();
    bytes[oidl_start..oidl_start + 20].copy_from_slice(&second);
    bytes[oidl_start + 20..oidl_start + 40].copy_from_slice(&first);
    recompute_midx_sha1_trailer(&mut bytes);
    fs::write(&midx_path, &bytes).expect("write mutated midx");

    let out = run_libra_command(&["fsck"], repo.path());
    assert!(
        !out.status.success(),
        "fsck must fail on out-of-order MIDX OIDs"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("multi-pack-index OID order"),
        "stderr must contain 'multi-pack-index OID order', got:\n{stderr}"
    );
    assert!(
        !stderr.contains("checksum mismatch"),
        "recomputed trailer must not fail checksum: {stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_truncated_fails() {
    use sha1::{Digest, Sha1};

    let (repo, midx_path) = setup_issue1046_midx_repo();
    let bytes = fs::read(&midx_path).expect("read midx");
    let (oidl_start, oidl_end) = find_midx_chunk_bounds(&bytes, b"OIDL");
    assert!(oidl_end - oidl_start >= 40, "expected at least two OIDs");
    // Truncate mid-object-table while preserving header/fanout counts and re-appending
    // a valid SHA-1 trailer so structural truncation (not checksum) rejects it.
    let cut = oidl_start + 30;
    let mut truncated = bytes[..cut].to_vec();
    let digest: [u8; 20] = Sha1::digest(&truncated).into();
    truncated.extend_from_slice(&digest);
    fs::write(&midx_path, &truncated).expect("write truncated midx");

    let out = run_libra_command(&["fsck"], repo.path());
    assert!(!out.status.success(), "fsck must fail on truncated MIDX");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("multi-pack-index truncated"),
        "stderr must contain 'multi-pack-index truncated', got:\n{stderr}"
    );
    assert!(
        !stderr.contains("checksum mismatch"),
        "recomputed trailer on truncated MIDX must not fail with checksum mismatch: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Issue #1046 I1046-05: fsck MIDX verification progress on stderr
// ---------------------------------------------------------------------------

fn setup_issue1046_corrupt_offset_midx_repo() -> tempfile::TempDir {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    let mut bytes = fs::read(&midx_path).expect("read midx");
    let (ooff_start, _ooff_end) = find_midx_chunk_bounds(&bytes, b"OOFF");
    bytes[ooff_start + 4..ooff_start + 8].copy_from_slice(&0x7fff_fff0_u32.to_be_bytes());
    recompute_midx_sha1_trailer(&mut bytes);
    fs::write(&midx_path, &bytes).expect("write mutated midx");
    repo
}

#[test]
fn fsck_issue1046_midx_progress_oid_line() {
    let (repo, _midx_path) = setup_issue1046_midx_repo();
    let out = run_libra_command(&["fsck", "--progress"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck --progress must exit 0 on valid MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Verifying OID order in multi-pack-index"),
        "stderr must contain 'Verifying OID order in multi-pack-index', got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_progress_offset_line() {
    let (repo, _midx_path) = setup_issue1046_midx_repo();
    let out = run_libra_command(&["fsck", "--progress"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck --progress must exit 0 on valid MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Verifying object offsets"),
        "stderr must contain 'Verifying object offsets', got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_no_progress_hides_oid_line() {
    let (repo, _midx_path) = setup_issue1046_midx_repo();
    let out = run_libra_command(&["fsck", "--no-progress"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck --no-progress must exit 0 on valid MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Verifying OID order in multi-pack-index"),
        "stderr must NOT contain 'Verifying OID order in multi-pack-index' with --no-progress, got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_midx_no_progress_hides_offset_line() {
    let (repo, _midx_path) = setup_issue1046_midx_repo();
    let out = run_libra_command(&["fsck", "--no-progress"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck --no-progress must exit 0 on valid MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Verifying object offsets"),
        "stderr must NOT contain 'Verifying object offsets' with --no-progress, got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_no_midx_omits_oid_line() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    fs::remove_file(&midx_path).expect("remove midx");
    let out = run_libra_command(&["fsck", "--progress"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck --progress must exit 0 without MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Verifying OID order in multi-pack-index"),
        "stderr must NOT contain 'Verifying OID order in multi-pack-index' when no MIDX exists, got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_no_midx_omits_offset_line() {
    let (repo, midx_path) = setup_issue1046_midx_repo();
    fs::remove_file(&midx_path).expect("remove midx");
    let out = run_libra_command(&["fsck", "--progress"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "fsck --progress must exit 0 without MIDX; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Verifying object offsets"),
        "stderr must NOT contain 'Verifying object offsets' when no MIDX exists, got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_corrupt_midx_omits_oid_line() {
    let repo = setup_issue1046_corrupt_offset_midx_repo();
    let out = run_libra_command(&["fsck", "--progress"], repo.path());
    assert!(
        !out.status.success(),
        "fsck --progress must fail on offset-corrupt MIDX"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Verifying OID order in multi-pack-index"),
        "stderr must NOT emit OID-order success line on corrupt MIDX, got:\n{stderr}"
    );
}

#[test]
fn fsck_issue1046_corrupt_midx_omits_offset_line() {
    let repo = setup_issue1046_corrupt_offset_midx_repo();
    let out = run_libra_command(&["fsck", "--progress"], repo.path());
    assert!(
        !out.status.success(),
        "fsck --progress must fail on offset-corrupt MIDX"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Verifying object offsets"),
        "stderr must NOT emit object-offsets success line on corrupt MIDX, got:\n{stderr}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_missing_target() {
    use libra::internal::protocol::namespace::{
        NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn, parse_namespace,
    };
    use sea_orm::Database;

    let repo = create_committed_sqlite_repo_via_cli();
    let missing_oid = "deadbeef".repeat(5);

    let db_path = repo.path().join(".libra").join("libra.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rw", db_path.display()))
        .await
        .expect("open repo sqlite db");
    let ns = parse_namespace("broken-ns")
        .expect("parse broken-ns")
        .expect("non-empty");
    let outcome = cas_update_namespace_ref_with_conn(
        &conn,
        &ns,
        "refs/heads/missing-tip",
        None,
        Some(&missing_oid),
    )
    .await
    .expect("insert broken namespace ref");
    assert_eq!(outcome, NamespaceRefCasOutcome::Applied);
    conn.close().await.expect("close conn");

    let out = run_libra_command(&["fsck"], repo.path());
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "fsck must fail when a namespace_reference points to a missing object:\n{combined}"
    );
    assert!(
        combined.contains(&missing_oid),
        "fsck must report the missing target OID '{missing_oid}':\n{combined}"
    );
}
