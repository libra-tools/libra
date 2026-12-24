//! Integration tests for `rev-parse` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use super::*;

/// Assert that `rev-parse --show-toplevel` prints the expected repository root.
///
/// Test coverage: the three direct worktree/storage-dir tests below pass temp
/// paths through both `/var` and canonical `/private/var` spellings on macOS,
/// while the symlink case verifies that an entered storage symlink still maps to
/// the canonical worktree root.
fn assert_show_toplevel_stdout_eq(output: &std::process::Output, expected: &std::path::Path) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.trim().starts_with(r"\\?\"),
        "--show-toplevel leaked a Windows verbatim prefix: {stdout:?}"
    );
    let actual = std::path::PathBuf::from(stdout.trim());
    assert_eq!(
        actual
            .canonicalize()
            .expect("failed to canonicalize rev-parse output path"),
        expected
            .canonicalize()
            .expect("failed to canonicalize expected repo path")
    );
}

#[test]
fn test_rev_parse_head_resolves_commit() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&output, "rev-parse HEAD");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let value = stdout.trim();
    assert_eq!(value.len(), 40, "expected full hash, got: {value}");
    assert!(value.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn test_rev_parse_head_resolves_multi_hop_symbolic_branch_chain() {
    let repo = create_committed_repo_via_cli();
    let expected = run_libra_command(&["rev-parse", "--verify", "HEAD"], repo.path());
    assert_cli_success(&expected, "rev-parse HEAD before adding symbolic hops");
    let expected = String::from_utf8_lossy(&expected.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
            repo.path(),
        ),
        "alias to main",
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/alias"], repo.path()),
        "HEAD to alias",
    );

    for args in [
        &["rev-parse", "HEAD"][..],
        &["rev-parse", "--verify", "HEAD"][..],
    ] {
        let output = run_libra_command(args, repo.path());
        assert_cli_success(&output, "rev-parse HEAD through a multi-hop chain");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn test_rev_parse_short_head_returns_non_ambiguous_hash() {
    let repo = create_committed_repo_via_cli();

    let full = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&full, "rev-parse HEAD (full)");
    let full_hash = String::from_utf8_lossy(&full.stdout).trim().to_string();

    let output = run_libra_command(&["rev-parse", "--short", "HEAD"], repo.path());
    assert_cli_success(&output, "rev-parse --short HEAD");

    let short_hash = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(
        short_hash.len() >= 7,
        "expected abbreviated hash, got: {short_hash}"
    );
    assert!(short_hash.len() <= full_hash.len());
    assert!(full_hash.starts_with(&short_hash));

    let resolved = run_libra_command(&["rev-parse", short_hash.as_str()], repo.path());
    assert_cli_success(&resolved, "rev-parse <short-hash>");
    assert_eq!(String::from_utf8_lossy(&resolved.stdout).trim(), full_hash);
}

/// Create a repo with two commits so the object database has several objects.
fn repo_with_two_commits() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("second.txt"), "second\n").expect("write second file");
    let add = run_libra_command(&["add", "second.txt"], repo.path());
    assert_cli_success(&add, "add second file");
    let commit = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&commit, "commit second file");
    repo
}

/// M-OID O1/O2: after `repack` the same object exists both as a loose object
/// and in a pack (or, after two `repack -a -d`, in two packs). A unique short
/// prefix must still resolve instead of being reported as ambiguous.
#[test]
fn test_short_oid_after_repack_matrix() {
    let repo = repo_with_two_commits();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let full_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    // O1: loose + pack coexistence (`repack` without `-d` keeps loose objects).
    let repack = run_libra_command(&["repack"], repo.path());
    assert_cli_success(&repack, "repack (loose + pack)");

    for prefix in [&full_hash[..10], &full_hash[..4]] {
        let out = run_libra_command(&["rev-parse", prefix], repo.path());
        assert_cli_success(&out, &format!("rev-parse {prefix} after loose+pack repack"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            full_hash,
            "short prefix {prefix} must resolve to {full_hash}"
        );
    }

    // O2: two `repack -a -d` runs leave the same objects in two packs.
    let first = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&first, "repack -a -d (first)");
    let second = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&second, "repack -a -d (second)");

    for prefix in [&full_hash[..10], &full_hash[..4]] {
        let out = run_libra_command(&["rev-parse", prefix], repo.path());
        assert_cli_success(&out, &format!("rev-parse {prefix} after multi-pack repack"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            full_hash,
            "short prefix {prefix} must resolve to {full_hash} after multi-pack repack"
        );
    }
}

/// M-OID O5: the same loose+pack dedup holds for a SHA-256 repository.
#[test]
fn test_short_oid_after_repack_sha256() {
    let repo = create_committed_repo_with_format("sha256");
    fs::write(repo.path().join("second.txt"), "second\n").expect("write second file");
    let add = run_libra_command(&["add", "second.txt"], repo.path());
    assert_cli_success(&add, "add second file (sha256)");
    let commit = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&commit, "commit second file (sha256)");

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD (sha256)");
    let full_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_eq!(full_hash.len(), 64, "sha256 full hash must be 64 hex chars");

    let repack = run_libra_command(&["repack"], repo.path());
    assert_cli_success(&repack, "repack (sha256 loose + pack)");

    for prefix in [&full_hash[..10], &full_hash[..4]] {
        let out = run_libra_command(&["rev-parse", prefix], repo.path());
        assert_cli_success(&out, &format!("rev-parse {prefix} (sha256 after repack)"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            full_hash,
            "sha256 short prefix {prefix} must resolve to {full_hash}"
        );
    }
}

/// M-AMB A1/A2/A4/A5: two DISTINCT blobs sharing a 4-hex prefix produce the
/// shared Git-style ambiguity diagnostic (`error: short object ID <p> is
/// ambiguous` + `The candidates are:` hint with `<abbrev> <type>` lines);
/// `--json` exposes full OID/type/abbrev details; after `repack -a -d` the
/// candidate list is unchanged (no duplicates); `cat-file` and `show` emit the
/// same diagnostic family. Exit code 129 + LBR-CLI-003 per ADR-MX-02.
#[test]
fn test_ambiguous_short_oid_hint_matrix() {
    let repo = create_committed_repo_via_cli();
    let fixture = create_ambiguous_prefix_fixture(repo.path());
    let prefix = fixture.prefix.clone();

    // A1: human diagnostic with git-style message and candidate list.
    let output = run_libra_command(&["rev-parse", &prefix], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "ambiguous rev-parse must exit 129, got {:?} / {} / {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 129);
    assert!(
        human.contains(&format!("error: short object ID {prefix} is ambiguous")),
        "unexpected human stderr: {human}"
    );
    assert!(
        human.contains("Hint: The candidates are:"),
        "stderr: {human}"
    );

    let candidates = report.details["candidates"]
        .as_array()
        .expect("details.candidates must be an array");
    assert!(
        candidates.len() >= 2,
        "expected at least the two colliding blobs, got {candidates:?}"
    );
    // Storage-order (ascending OID) candidate lines, one per distinct object.
    let mut candidate_oids = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let oid = candidate["oid"]
            .as_str()
            .expect("candidate oid")
            .to_string();
        let object_type = candidate["type"].as_str().expect("candidate type");
        let abbrev = candidate["abbrev"].as_str().expect("candidate abbrev");
        assert_eq!(oid.len(), 40, "candidate oid must be a full hash");
        assert!(oid.starts_with(&prefix), "{oid} must share prefix {prefix}");
        assert!(
            oid.starts_with(abbrev) && abbrev.len() >= 7,
            "abbrev {abbrev} must be a >= 7-char prefix of {oid}"
        );
        assert!(
            ["blob", "tree", "commit", "tag"].contains(&object_type),
            "unexpected candidate type {object_type}"
        );
        // The hint lists `<abbrev> <type>` lines exactly like Git's
        // show_ambiguous_object (Libra renders the `Hint:` prefix house-style).
        assert!(
            human.contains(&format!("  {abbrev} {object_type}")),
            "hint must list {abbrev} {object_type}, stderr: {human}"
        );
        candidate_oids.push(oid);
    }
    assert!(
        candidate_oids.windows(2).all(|pair| pair[0] <= pair[1]),
        "candidates must be sorted by OID: {candidate_oids:?}"
    );
    // The two colliding fixture blobs must both appear.
    for oid in &fixture.oids {
        assert!(
            candidate_oids.iter().any(|candidate| candidate == oid),
            "fixture blob {oid} missing from candidates {candidate_oids:?}"
        );
    }

    // A2: after `repack -a -d` the same candidates appear with no duplicates.
    let repack = run_libra_command(&["repack", "-a", "-d"], repo.path());
    assert_cli_success(&repack, "repack -a -d for M-AMB A2");
    let output = run_libra_command(&["rev-parse", &prefix], repo.path());
    assert_eq!(output.status.code(), Some(129));
    let (_, report_after) = parse_cli_error_stderr(&output.stderr);
    let candidates_after = report_after.details["candidates"]
        .as_array()
        .expect("details.candidates must be an array after repack");
    assert_eq!(
        candidates_after.len(),
        candidates.len(),
        "repack must not duplicate or drop candidates"
    );

    // A4: `--json` puts the same candidates in the error envelope details.
    let output = run_libra_command(&["rev-parse", "--json", &prefix], repo.path());
    assert_eq!(output.status.code(), Some(129));
    let (_, json_report) = parse_cli_error_stderr(&output.stderr);
    let json_candidates = json_report.details["candidates"]
        .as_array()
        .expect("json details.candidates must be an array");
    assert_eq!(json_candidates.len(), candidates.len());
    for candidate in json_candidates {
        let oid = candidate["oid"].as_str().expect("candidate oid");
        assert!(
            ["blob", "tree", "commit", "tag"]
                .contains(&candidate["type"].as_str().expect("candidate type")),
            "unexpected json candidate: {candidate:?}"
        );
        assert!(candidate_oids.iter().any(|candidate| candidate == oid));
    }

    // A5: cat-file and show emit the same diagnostic family.
    for args in [vec!["cat-file", "-t", &prefix], vec!["show", &prefix]] {
        let output = run_libra_command(&args, repo.path());
        assert_eq!(
            output.status.code(),
            Some(129),
            "{} must exit 129 on ambiguity",
            args.join(" ")
        );
        let (human, _) = parse_cli_error_stderr(&output.stderr);
        assert!(
            human.contains(&format!("error: short object ID {prefix} is ambiguous")),
            "{} stderr: {human}",
            args.join(" ")
        );
    }
}

#[test]
fn test_rev_parse_abbrev_ref_head_returns_branch_name() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], repo.path());
    assert_cli_success(&output, "rev-parse --abbrev-ref HEAD");

    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "main");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_abbrev_ref_remote_tracking_ref_returns_short_name() {
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let head = Head::current_commit().await.expect("expected HEAD commit");
    Branch::update_branch(
        "refs/remotes/origin/main",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .expect("failed to create remote-tracking ref");

    let output = run_libra_command(&["rev-parse", "--abbrev-ref", "origin/main"], repo.path());
    assert_cli_success(&output, "rev-parse --abbrev-ref origin/main");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "origin/main"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_abbrev_ref_multi_segment_remote_tracking_ref_returns_short_name() {
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let head = Head::current_commit().await.expect("expected HEAD commit");
    Branch::update_branch(
        "refs/remotes/upstream/origin/main",
        &head.to_string(),
        Some("upstream/origin"),
    )
    .await
    .expect("failed to create multi-segment remote-tracking ref");

    let output = run_libra_command(
        &["rev-parse", "--abbrev-ref", "upstream/origin/main"],
        repo.path(),
    );
    assert_cli_success(&output, "rev-parse --abbrev-ref upstream/origin/main");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "upstream/origin/main"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_abbrev_ref_lowercase_head_resolves_branch_name() {
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let head = Head::current_commit().await.expect("expected HEAD commit");
    Branch::update_branch("head", &head.to_string(), None)
        .await
        .expect("failed to create lowercase head branch");

    let output = run_libra_command(&["rev-parse", "--abbrev-ref", "head"], repo.path());
    assert_cli_success(&output, "rev-parse --abbrev-ref head");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "head");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_abbrev_ref_refs_heads_returns_short_name() {
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let output = run_libra_command(
        &["rev-parse", "--abbrev-ref", "refs/heads/main"],
        repo.path(),
    );
    assert_cli_success(&output, "rev-parse --abbrev-ref refs/heads/main");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "main");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_abbrev_ref_refs_remotes_returns_short_name() {
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let head = Head::current_commit().await.expect("expected HEAD commit");
    Branch::update_branch(
        "refs/remotes/origin/main",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .expect("failed to create remote-tracking ref");

    let output = run_libra_command(
        &["rev-parse", "--abbrev-ref", "refs/remotes/origin/main"],
        repo.path(),
    );
    assert_cli_success(&output, "rev-parse --abbrev-ref refs/remotes/origin/main");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "origin/main"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_abbrev_ref_prefers_exact_local_refs_remotes_name() {
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let head = Head::current_commit().await.expect("expected HEAD commit");
    Branch::update_branch("refs/remotes/origin/main", &head.to_string(), None)
        .await
        .expect("failed to create local branch named like remote-tracking ref");

    let output = run_libra_command(
        &["rev-parse", "--abbrev-ref", "refs/remotes/origin/main"],
        repo.path(),
    );
    assert_cli_success(
        &output,
        "rev-parse --abbrev-ref exact local refs/remotes/origin/main",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "refs/remotes/origin/main"
    );
}

#[test]
fn test_rev_parse_show_toplevel_repo_named_storage_dir_returns_repo_root() {
    let parent = tempdir().expect("failed to create parent directory");
    let repo_path = parent.path().join(libra::utils::util::ROOT_DIR);
    init_repo_via_cli(&repo_path);

    let output = run_libra_command(&["rev-parse", "--show-toplevel"], &repo_path);
    assert_cli_success(
        &output,
        "rev-parse --show-toplevel from repo root named .libra",
    );

    // Scenario: a repository whose worktree itself is named `.libra` must not
    // be mistaken for the internal storage directory.
    assert_show_toplevel_stdout_eq(&output, &repo_path);
}

#[test]
fn test_rev_parse_show_toplevel_returns_repo_root() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["rev-parse", "--show-toplevel"], repo.path());
    assert_cli_success(&output, "rev-parse --show-toplevel from repo root");

    // Scenario: the normal worktree-root invocation returns the root path,
    // allowing platform-specific tempdir symlinks to differ only in spelling.
    assert_show_toplevel_stdout_eq(&output, repo.path());
}

#[test]
fn test_rev_parse_show_toplevel_from_storage_dir_returns_repo_root() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    let storage = repo.path().join(libra::utils::util::ROOT_DIR);

    let output = run_libra_command(&["rev-parse", "--show-toplevel"], &storage);
    assert_cli_success(&output, "rev-parse --show-toplevel from .libra");

    // Scenario: entering the physical `.libra` storage directory reports the
    // enclosing worktree root rather than the storage path itself.
    assert_show_toplevel_stdout_eq(&output, repo.path());
}

#[cfg(unix)]
#[test]
fn test_rev_parse_show_toplevel_from_symlinked_storage_dir_returns_repo_root() {
    use std::os::unix::fs::symlink;

    let temp_root = tempdir().expect("failed to create temp root");
    let repo = temp_root.path().join("repo");
    init_repo_via_cli(&repo);

    let storage = repo.join(libra::utils::util::ROOT_DIR);
    let storage_link = temp_root.path().join("storage-link");
    symlink(&storage, &storage_link).expect("failed to create storage symlink");

    let output = run_libra_command(&["rev-parse", "--show-toplevel"], &storage_link);
    assert_cli_success(&output, "rev-parse --show-toplevel from symlinked .libra");

    // Scenario: a symlink pointing at `.libra` is resolved back to the real
    // worktree root, matching Git's behavior for storage-directory traversal.
    assert_show_toplevel_stdout_eq(&output, &repo);
}

#[test]
fn test_rev_parse_show_toplevel_in_bare_repo_returns_work_tree_error() {
    let repo = tempdir().expect("failed to create repository root");
    let bare_repo = repo.path().join("repo.git");

    let init_output = run_libra_command(
        &["init", "--bare", "repo.git", "--vault", "false"],
        repo.path(),
    );
    assert_cli_success(&init_output, "init bare repo for rev-parse test");

    let output = run_libra_command(&["rev-parse", "--show-toplevel"], &bare_repo);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(stderr.contains("this operation must be run in a work tree"));
    assert_eq!(report.error_code, "LBR-REPO-003");
}

#[test]
fn test_rev_parse_show_toplevel_rejects_spec() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["rev-parse", "--show-toplevel", "HEAD"], repo.path());

    assert!(!output.status.success(), "command unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("unexpected argument"),
        "stderr: {stderr}"
    );
}

#[test]
fn test_rev_parse_invalid_target_returns_cli_error_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["rev-parse", "badref"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(stderr.contains("not a valid object name: 'badref'"));
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn test_rev_parse_verify_resolves_single_object() {
    let repo = create_committed_repo_via_cli();
    let verify = run_libra_command(&["rev-parse", "--verify", "HEAD"], repo.path());
    assert_cli_success(&verify, "rev-parse --verify HEAD");
    let plain = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&verify.stdout).trim(),
        String::from_utf8_lossy(&plain.stdout).trim(),
        "--verify should print the same hash as a plain resolve"
    );
}

#[test]
fn test_rev_parse_verify_unresolvable_exits_128() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(
        &["rev-parse", "--verify", "definitely-not-a-ref"],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Needed a single revision"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_rev_parse_verify_quiet_unresolvable_exits_1_silently() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["--quiet", "rev-parse", "--verify", "nope"], repo.path());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "quiet --verify must print nothing"
    );
    assert!(
        output.stderr.is_empty(),
        "quiet --verify must not print a diagnostic, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_rev_parse_default_used_when_no_spec() {
    let repo = create_committed_repo_via_cli();
    let with_default = run_libra_command(&["rev-parse", "--default", "HEAD"], repo.path());
    assert_cli_success(&with_default, "rev-parse --default HEAD");
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&with_default.stdout).trim(),
        String::from_utf8_lossy(&head.stdout).trim(),
        "--default should resolve to HEAD when no SPEC is given"
    );
}

/// Bare `rev-parse` prints nothing and exits 0, matching Git (#1054).
#[test]
fn test_rev_parse_no_args_prints_nothing() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["rev-parse"], repo.path());
    assert_cli_success(&output, "rev-parse (no args)");
    assert!(
        output.stdout.is_empty(),
        "rev-parse with no arguments must print nothing, got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    // `--verify` with no revision still fails 128 ("Needed a single
    // revision"), so the empty-spec path stays single-revision-aware.
    let output = run_libra_command(&["rev-parse", "--verify"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "rev-parse --verify with no SPEC must fail with exit 128, got: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_rev_parse_is_inside_work_tree_true() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rev-parse", "--is-inside-work-tree"], repo.path());
    assert_cli_success(&output, "rev-parse --is-inside-work-tree");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "true");
}

#[test]
fn test_rev_parse_git_dir_points_at_libra_dir() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rev-parse", "--git-dir"], repo.path());
    assert_cli_success(&output, "rev-parse --git-dir");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().contains(".libra"),
        "git-dir should point at the .libra dir, got {stdout}"
    );
}

#[test]
fn test_rev_parse_keeps_tag_object_and_supports_typed_tree_peel() {
    let repo = create_committed_repo_via_cli();
    let tag_id = create_non_commit_tag_object(repo.path());

    let output = run_libra_command(&["rev-parse", tag_id.as_str()], repo.path());
    assert_cli_success(&output, "rev-parse raw tag object");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), tag_id);

    let peeled = run_libra_command(&["rev-parse", &format!("{tag_id}^{{tree}}")], repo.path());
    assert_cli_success(&peeled, "rev-parse tag^{tree}");
    let tree_id = String::from_utf8_lossy(&peeled.stdout).trim().to_string();
    let object_type = run_libra_command(&["cat-file", "-t", &tree_id], repo.path());
    assert_cli_success(&object_type, "cat-file -t peeled tree");
    assert_eq!(String::from_utf8_lossy(&object_type.stdout).trim(), "tree");
}

#[test]
fn test_rev_parse_json_returns_envelope() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "rev-parse", "HEAD"], repo.path());
    assert_cli_success(&output, "json rev-parse HEAD");

    let json = parse_json_stdout(&output);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "rev-parse");
    assert_eq!(json["data"]["mode"], "resolve");
    assert_eq!(json["data"]["input"], "HEAD");
    assert!(json["data"]["value"].as_str().is_some());
}

#[test]
fn test_rev_parse_machine_returns_single_json_line() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--machine", "rev-parse", "HEAD"], repo.path());
    assert_cli_success(&output, "machine rev-parse HEAD");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected one JSON line, got: {stdout}"
    );

    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("expected JSON");
    assert_eq!(parsed["command"], "rev-parse");
    assert_eq!(parsed["data"]["mode"], "resolve");
}

/// `libra rev-parse --help` surfaces the EXAMPLES banner so users see
/// the four mutually-exclusive modes (resolve / --short / --abbrev-ref
/// / --show-toplevel) plus the JSON variant for agents. Cross-cutting
/// `--help` EXAMPLES rollout per `docs/development/commands/_general.md` item B.
#[test]
fn test_rev_parse_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for rev-parse --help");
    let output = run_libra_command(&["rev-parse", "--help"], repo.path());
    assert!(
        output.status.success(),
        "rev-parse --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "rev-parse --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra rev-parse HEAD",
        "libra rev-parse main~3",
        "libra rev-parse --short HEAD",
        "libra rev-parse --abbrev-ref HEAD",
        "libra rev-parse --show-toplevel",
        "libra rev-parse --json HEAD",
    ] {
        assert!(
            stdout.contains(invocation),
            "rev-parse --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

#[test]
fn test_rev_parse_show_prefix_at_root() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rev-parse", "--show-prefix"], repo.path());
    assert_cli_success(&output, "rev-parse --show-prefix");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        "",
        "show-prefix at repo root should be empty"
    );
}

#[test]
fn test_rev_parse_show_prefix_in_subdir() {
    let repo = create_committed_repo_via_cli();
    let subdir = repo.path().join("src");
    std::fs::create_dir_all(&subdir).expect("create subdir");
    let output = run_libra_command(&["rev-parse", "--show-prefix"], &subdir);
    assert_cli_success(&output, "rev-parse --show-prefix in subdir");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        "src/",
        "show-prefix in subdir should be 'src/'"
    );

    let nested = subdir.join("nested");
    std::fs::create_dir_all(&nested).expect("create nested subdir");
    let nested_output = run_libra_command(&["rev-parse", "--show-prefix"], &nested);
    assert_cli_success(&nested_output, "rev-parse --show-prefix in nested subdir");
    assert_eq!(
        String::from_utf8_lossy(&nested_output.stdout).trim(),
        "src/nested/",
        "show-prefix components must use '/' separators"
    );
}

#[test]
fn test_rev_parse_show_cdup_at_root() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rev-parse", "--show-cdup"], repo.path());
    assert_cli_success(&output, "rev-parse --show-cdup");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "", "show-cdup at repo root should be empty");
}

#[test]
fn test_rev_parse_show_cdup_in_subdir() {
    let repo = create_committed_repo_via_cli();
    let subdir = repo.path().join("a").join("b");
    std::fs::create_dir_all(&subdir).expect("create subdir");
    let output = run_libra_command(&["rev-parse", "--show-cdup"], &subdir);
    assert_cli_success(&output, "rev-parse --show-cdup in subdir");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.trim(),
        "../../",
        "show-cdup in a/b should be '../../'"
    );

    let deeper = subdir.join("c");
    std::fs::create_dir_all(&deeper).expect("create deeper subdir");
    let deeper_output = run_libra_command(&["rev-parse", "--show-cdup"], &deeper);
    assert_cli_success(&deeper_output, "rev-parse --show-cdup in a/b/c");
    assert_eq!(
        String::from_utf8_lossy(&deeper_output.stdout).trim(),
        "../../../",
        "show-cdup depth must follow the normalized relative path"
    );
}

#[cfg(windows)]
#[test]
fn test_rev_parse_show_prefix_and_cdup_normalize_case_alias_cwd() {
    let repo = create_committed_repo_via_cli();
    let actual = repo.path().join("CaseDir").join("SubDir");
    std::fs::create_dir_all(&actual).expect("create mixed-case subdir");
    let alias = repo.path().join("casedir").join("subdir");

    let prefix = run_libra_command(&["rev-parse", "--show-prefix"], &alias);
    assert_cli_success(&prefix, "show-prefix through Windows case alias");
    assert_eq!(
        String::from_utf8_lossy(&prefix.stdout).trim(),
        "CaseDir/SubDir/",
        "canonicalized cwd must match canonicalized worktree root"
    );

    let cdup = run_libra_command(&["rev-parse", "--show-cdup"], &alias);
    assert_cli_success(&cdup, "show-cdup through Windows case alias");
    assert_eq!(
        String::from_utf8_lossy(&cdup.stdout).trim(),
        "../../",
        "case-only cwd differences must not inflate cdup depth"
    );
}

#[test]
fn test_rev_parse_short_with_length() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rev-parse", "--short=8", "HEAD"], repo.path());
    assert_cli_success(&output, "rev-parse --short=8 HEAD");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim().len(), 8, "short=8 should produce 8-char hash");
}

#[test]
fn test_rev_parse_is_inside_git_dir() {
    let repo = create_committed_repo_via_cli();

    // From the worktree root: not inside the .libra directory.
    let out = run_libra_command(&["rev-parse", "--is-inside-git-dir"], repo.path());
    assert_cli_success(&out, "rev-parse --is-inside-git-dir from worktree");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "false");

    // From inside the .libra directory: true (Libra's GIT_DIR equivalent).
    let libra_dir = repo.path().join(".libra");
    let out = run_libra_command(&["rev-parse", "--is-inside-git-dir"], &libra_dir);
    assert_cli_success(&out, "rev-parse --is-inside-git-dir from .libra");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");
}

#[test]
fn test_rev_parse_absolute_git_dir_is_canonical_absolute() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let out = run_libra_command(&["rev-parse", "--absolute-git-dir"], p);
    assert_cli_success(&out, "rev-parse --absolute-git-dir");
    let abs = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        std::path::Path::new(&abs).is_absolute(),
        "absolute path: {abs:?}"
    );
    assert!(abs.ends_with(".libra"), "points at .libra: {abs:?}");

    // In Libra `--git-dir` is already absolute, so the two coincide.
    let gd = run_libra_command(&["rev-parse", "--git-dir"], p);
    assert_cli_success(&gd, "rev-parse --git-dir");
    assert_eq!(
        abs,
        String::from_utf8_lossy(&gd.stdout).trim(),
        "--absolute-git-dir matches --git-dir"
    );

    // Mutually exclusive with --git-dir.
    let both = run_libra_command(&["rev-parse", "--absolute-git-dir", "--git-dir"], p);
    assert!(!both.status.success(), "conflicting flags rejected");
}

#[test]
fn test_rev_parse_sq_single_quotes_resolved_object() {
    let repo = create_committed_repo_via_cli();

    let plain = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&plain, "rev-parse HEAD");
    let hash = String::from_utf8_lossy(&plain.stdout).trim().to_string();

    // `--sq` single-quotes the resolved object name.
    let sq = run_libra_command(&["rev-parse", "--sq", "HEAD"], repo.path());
    assert_cli_success(&sq, "rev-parse --sq HEAD");
    let quoted = String::from_utf8_lossy(&sq.stdout).trim().to_string();
    assert_eq!(quoted, format!("'{hash}'"), "expected single-quoted hash");

    // `--sq` does not quote the repository-query modes (matches Git).
    let toplevel = run_libra_command(&["rev-parse", "--sq", "--show-toplevel"], repo.path());
    assert_cli_success(&toplevel, "rev-parse --sq --show-toplevel");
    let path = String::from_utf8_lossy(&toplevel.stdout).trim().to_string();
    assert!(
        !path.starts_with('\'') && !path.ends_with('\''),
        "query modes must not be shell-quoted: {path:?}"
    );
}

#[test]
fn test_rev_parse_symbolic_full_name() {
    // `--symbolic-full-name` resolves a spec to its full ref name (refs/heads,
    // refs/tags, or HEAD's branch), prints nothing for a valid non-ref object, and
    // fails with exit 128 for an unresolvable name — matching git rev-parse.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head_branch = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], p).stdout,
    )
    .trim()
    .to_string();
    let full = format!("refs/heads/{head_branch}");

    let out = |args: &[&str]| {
        let o = run_libra_command(args, p);
        (
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            o.status.code(),
        )
    };

    // HEAD -> its branch's full name.
    let (v, code) = out(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, full, "HEAD resolves to its full branch ref");

    let (v, code) = out(&["rev-parse", "--symbolic-full-name", "@"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, full, "@ resolves like HEAD in symbolic-full-name mode");

    let (v, code) = out(&["rev-parse", "--abbrev-ref", "@"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, head_branch, "@ resolves like HEAD in abbrev-ref mode");

    // A bare branch name -> refs/heads/<name>.
    let (v, _) = out(&["rev-parse", "--symbolic-full-name", &head_branch]);
    assert_eq!(v, full);

    // refs/heads/<name> is returned verbatim.
    let (v, _) = out(&["rev-parse", "--symbolic-full-name", &full]);
    assert_eq!(v, full);

    // A tag -> refs/tags/<name>.
    assert_cli_success(&run_libra_command(&["tag", "v9.9"], p), "create tag v9.9");
    let (v, code) = out(&["rev-parse", "--symbolic-full-name", "v9.9"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, "refs/tags/v9.9");

    // A valid object that is not a ref (the commit SHA) prints nothing, exit 0 —
    // byte-exact empty stdout (not even a trailing newline).
    let sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let commit_out = run_libra_command(&["rev-parse", "--symbolic-full-name", &sha], p);
    assert_eq!(commit_out.status.code(), Some(0));
    assert!(
        commit_out.stdout.is_empty(),
        "a non-ref commit object emits no bytes: {:?}",
        String::from_utf8_lossy(&commit_out.stdout)
    );

    // A raw tree object id (not a ref) also prints nothing, exit 0.
    let tree_sha =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
            .lines()
            .find_map(|l| l.strip_prefix("tree ").map(|s| s.trim().to_string()))
            .expect("HEAD commit lists a tree");
    let tree_out = run_libra_command(&["rev-parse", "--symbolic-full-name", &tree_sha], p);
    assert_eq!(tree_out.status.code(), Some(0));
    assert!(
        tree_out.stdout.is_empty(),
        "a raw tree object id emits no bytes: {:?}",
        String::from_utf8_lossy(&tree_out.stdout)
    );

    // An unresolvable spec fails with exit 128 (git's "ambiguous argument").
    let (_, code) = out(&["rev-parse", "--symbolic-full-name", "definitely-not-a-ref"]);
    assert_eq!(code, Some(128), "unresolvable spec exits 128");

    // A malformed revision expression the strict parser rejects is unresolvable
    // (exit 128) — it must NOT be permissively re-resolved to empty/exit 0.
    let (_, code) = out(&["rev-parse", "--symbolic-full-name", "HEAD^garbage"]);
    assert_eq!(code, Some(128), "malformed peel/navigation spec exits 128");

    // Detached HEAD -> "HEAD".
    assert_cli_success(
        &run_libra_command(&["checkout", &sha], p),
        "detach HEAD at the commit",
    );
    let (v, code) = out(&["rev-parse", "--symbolic-full-name", "HEAD"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, "HEAD", "detached HEAD resolves to literal HEAD");
}

#[test]
fn test_rev_parse_symbolic_echoes_resolvable_specs_verbatim() {
    // `--symbolic` prints a resolvable spec "as close to the original input as
    // possible" — i.e. verbatim — rather than expanding a ref to its full name
    // (the way `--symbolic-full-name` does). An unresolvable name fails (exit 128).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head_branch = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], p).stdout,
    )
    .trim()
    .to_string();
    let full = format!("refs/heads/{head_branch}");

    let out = |args: &[&str]| {
        let o = run_libra_command(args, p);
        (
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            o.status.code(),
        )
    };

    // HEAD -> "HEAD" verbatim (NOT expanded to refs/heads/<branch>).
    let (v, code) = out(&["rev-parse", "--symbolic", "HEAD"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, "HEAD", "--symbolic echoes HEAD verbatim");

    // A bare branch name stays the bare name (the key contrast with
    // --symbolic-full-name, which would print {full}).
    let (v, code) = out(&["rev-parse", "--symbolic", &head_branch]);
    assert_eq!(code, Some(0));
    assert_eq!(v, head_branch, "--symbolic keeps the short branch name");
    assert_ne!(
        v, full,
        "--symbolic must NOT expand to the full ref name like --symbolic-full-name"
    );

    // A fully-qualified ref is echoed verbatim too.
    let (v, _) = out(&["rev-parse", "--symbolic", &full]);
    assert_eq!(v, full);

    // A tag stays the bare tag name (not refs/tags/<name>).
    assert_cli_success(&run_libra_command(&["tag", "v9.9"], p), "create tag v9.9");
    let (v, code) = out(&["rev-parse", "--symbolic", "v9.9"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, "v9.9");

    // A revision expression is echoed verbatim (git keeps `~`/`^` forms as-is).
    let (v, code) = out(&["rev-parse", "--symbolic", "HEAD~0"]);
    assert_eq!(code, Some(0));
    assert_eq!(v, "HEAD~0");

    // A bare commit SHA (a valid object that is not a ref) is echoed verbatim —
    // unlike --symbolic-full-name, which prints nothing for a non-ref object.
    let sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let (v, code) = out(&["rev-parse", "--symbolic", &sha]);
    assert_eq!(code, Some(0));
    assert_eq!(v, sha, "a bare object id is echoed verbatim");

    // A raw tree object id is also a valid object -> echoed verbatim.
    let tree_sha =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
            .lines()
            .find_map(|l| l.strip_prefix("tree ").map(|s| s.trim().to_string()))
            .expect("HEAD commit lists a tree");
    let (v, code) = out(&["rev-parse", "--symbolic", &tree_sha]);
    assert_eq!(code, Some(0));
    assert_eq!(v, tree_sha);

    // An unresolvable spec fails with exit 128 (Libra's documented divergence:
    // it errors on stderr rather than echoing the spec like git does).
    let bad = run_libra_command(&["rev-parse", "--symbolic", "definitely-not-a-ref"], p);
    assert_eq!(bad.status.code(), Some(128), "unresolvable spec exits 128");
    assert!(
        bad.stdout.is_empty(),
        "an unresolvable spec emits no stdout: {:?}",
        String::from_utf8_lossy(&bad.stdout)
    );

    // A malformed revision expression is unresolvable (exit 128).
    let (_, code) = out(&["rev-parse", "--symbolic", "HEAD^garbage"]);
    assert_eq!(code, Some(128));

    // Typed peel and fully-qualified ref navigation are valid revision
    // expressions. `--symbolic` preserves the spelling while plain rev-parse
    // emits the resolved object id.
    for spec in ["HEAD^{commit}", "HEAD^{tree}", &format!("{full}~0")] {
        let sym = run_libra_command(&["rev-parse", "--symbolic", spec], p);
        let plain = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&sym, &format!("rev-parse --symbolic {spec}"));
        assert_eq!(String::from_utf8_lossy(&sym.stdout).trim(), spec);
        assert_cli_success(&plain, &format!("rev-parse {spec}"));
    }

    // --symbolic and --symbolic-full-name are mutually exclusive (clap usage error).
    let conflict = run_libra_command(
        &["rev-parse", "--symbolic", "--symbolic-full-name", "HEAD"],
        p,
    );
    assert_eq!(
        conflict.status.code(),
        Some(129),
        "conflicting output modes are a usage error (Libra maps clap conflicts to 129)"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_parse_symbolic_full_name_remote_tracking_ref() {
    // A remote-tracking spec resolves to its full `refs/remotes/<remote>/<branch>`.
    let repo = tempdir().expect("failed to create repository root");
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    commit::execute(CommitArgs {
        message: Some("base".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let head = Head::current_commit().await.expect("expected HEAD commit");
    Branch::update_branch(
        "refs/remotes/origin/main",
        &head.to_string(),
        Some("origin"),
    )
    .await
    .expect("failed to create remote-tracking ref");

    let output = run_libra_command(
        &["rev-parse", "--symbolic-full-name", "origin/main"],
        repo.path(),
    );
    assert_cli_success(&output, "rev-parse --symbolic-full-name origin/main");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "refs/remotes/origin/main"
    );
}

#[test]
fn test_rev_parse_multiple_specs_resolve_each() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );
    let sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Each positional spec resolves on its own line (matching git rev-parse).
    let out = run_libra_command(&["rev-parse", "HEAD", "feature"], p);
    assert_cli_success(&out, "rev-parse HEAD feature");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec![sha.clone(), sha.clone()], "both specs resolve");
}

#[test]
fn test_rev_parse_output_filter_modes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );
    let sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "rev-parse filter");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // --flags: keep revisions (resolved) + flags, drop non-flag paths.
    assert_eq!(
        lines(&["rev-parse", "--flags", "HEAD", "feature", "-x", "--foo"]),
        vec![
            sha.clone(),
            sha.clone(),
            "-x".to_string(),
            "--foo".to_string()
        ]
    );
    // --no-flags: drop flags, keep revisions (and paths).
    assert_eq!(
        lines(&["rev-parse", "--no-flags", "HEAD", "-x", "feature"]),
        vec![sha.clone(), sha.clone()]
    );
    // --revs-only: keep only revisions, drop flags and non-rev paths.
    assert_eq!(
        lines(&[
            "rev-parse",
            "--revs-only",
            "HEAD",
            "-x",
            "definitely-not-a-rev"
        ]),
        vec![sha.clone()]
    );
    // --no-revs: drop revisions, keep flags and non-rev paths.
    assert_eq!(
        lines(&["rev-parse", "--no-revs", "HEAD", "-x", "afile"]),
        vec!["-x".to_string(), "afile".to_string()]
    );
    // `--` terminates flag detection and is itself emitted as part of the path
    // output (Git emits it so an argv can be reconstructed): a following `-x` is
    // then a path.
    assert_eq!(
        lines(&["rev-parse", "--no-revs", "HEAD", "--", "-x"]),
        vec!["--".to_string(), "-x".to_string()]
    );
    // ...but `--revs-only` (which drops paths) drops the `--` too.
    assert_eq!(
        lines(&["rev-parse", "--revs-only", "HEAD", "--", "-x"]),
        vec![sha.clone()]
    );

    // `--default` supplies the single arg to classify when no positional is given.
    assert_eq!(
        lines(&["rev-parse", "--revs-only", "--default", "HEAD"]),
        vec![sha.clone()]
    );

    // --quiet suppresses filter output (exit 0, nothing printed).
    let quiet = run_libra_command(&["--quiet", "rev-parse", "--flags", "HEAD", "-x"], p);
    assert_cli_success(&quiet, "quiet filter");
    assert!(quiet.stdout.is_empty(), "--quiet prints nothing");
}

#[test]
fn test_rev_parse_json_single_object_multi_array_and_filter() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );

    let json = |args: &[&str]| -> serde_json::Value {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "rev-parse --json");
        serde_json::from_slice(&out.stdout).expect("valid JSON")
    };

    // Single spec: `data` is a single object (the unchanged contract).
    let single = json(&["--json", "rev-parse", "HEAD"]);
    assert!(
        single["data"].is_object(),
        "single-spec data is an object: {single}"
    );

    // Multiple specs: `data` is a JSON array (one entry per spec), not multiple
    // envelopes.
    let multi = json(&["--json", "rev-parse", "HEAD", "feature"]);
    assert!(
        multi["data"].is_array(),
        "multi-spec data is an array: {multi}"
    );
    assert_eq!(multi["data"].as_array().unwrap().len(), 2);

    // Filter mode: `data` is a JSON array of the filtered tokens.
    let filter = json(&["--json", "rev-parse", "--revs-only", "HEAD", "-x"]);
    assert!(
        filter["data"].is_array(),
        "filter data is an array: {filter}"
    );
    assert_eq!(
        filter["data"].as_array().unwrap().len(),
        1,
        "only the rev kept"
    );
}

#[test]
fn test_rev_parse_dashdash_separator() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );
    let sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "rev-parse --");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // A LEADING `--` (clap strips it, routing paths to a separate field): in
    // `--revs-only` the path is dropped (empty output); in `--no-revs` the `--`
    // and path are both emitted.
    assert!(lines(&["rev-parse", "--revs-only", "--", "HEAD"]).is_empty());
    assert_eq!(
        lines(&["rev-parse", "--no-revs", "--", "HEAD"]),
        vec!["--".to_string(), "HEAD".to_string()]
    );

    // After `--`, a real branch name is a PATH, not a revision: `--revs-only`
    // must DROP it (not re-resolve it to a commit).
    assert_eq!(
        lines(&["rev-parse", "--revs-only", "HEAD", "--", "feature"]),
        vec![sha.clone()]
    );
    assert_eq!(
        lines(&["rev-parse", "--no-revs", "HEAD", "--", "feature"]),
        vec!["--".to_string(), "feature".to_string()]
    );

    // Non-filter mode also splits at `--`: resolved revision, then the `--` and
    // the paths after it verbatim (matching `git rev-parse <rev> -- <path>`).
    assert_eq!(
        lines(&["rev-parse", "HEAD", "--", "file"]),
        vec![sha.clone(), "--".to_string(), "file".to_string()]
    );
    assert_eq!(
        lines(&["rev-parse", "--", "file"]),
        vec!["--".to_string(), "file".to_string()]
    );

    // A BARE leading `--` (no paths after) is discarded by clap; its presence is
    // recovered from the raw argv so the `--` still prints, matching git.
    assert_eq!(lines(&["rev-parse", "--"]), vec!["--".to_string()]);
    assert_eq!(
        lines(&["rev-parse", "HEAD", "--"]),
        vec![sha.clone(), "--".to_string()]
    );
    // The bare `--` under filters: `--revs-only` drops it, `--no-revs` keeps it.
    assert!(lines(&["rev-parse", "--revs-only", "--"]).is_empty());
    assert_eq!(
        lines(&["rev-parse", "--no-revs", "--"]),
        vec!["--".to_string()]
    );
}

#[test]
fn test_rev_parse_verify_requires_single_revision() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );

    // `--verify` with one spec succeeds; with multiple it fails (exit 128) like
    // git's "Needed a single revision".
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "HEAD"], p),
        "verify one",
    );
    let multi = run_libra_command(&["rev-parse", "--verify", "HEAD", "feature"], p);
    assert_eq!(
        multi.status.code(),
        Some(128),
        "--verify with >1 revision exits 128: {}",
        String::from_utf8_lossy(&multi.stderr)
    );

    // The single-revision modes (`--verify`/`--short`) cannot be combined with
    // the output-filter flags — Git's behavior there is ill-defined, so Libra
    // rejects the combination with a usage error (exit 129).
    for args in [
        ["rev-parse", "--verify", "--revs-only", "HEAD"].as_slice(),
        ["rev-parse", "--short", "--no-revs", "HEAD"].as_slice(),
        ["rev-parse", "--short", "--revs-only", "HEAD", "feature"].as_slice(),
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{args:?} (single-rev mode + filter) is a usage error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `--verify` requires EXACTLY one revision: zero revisions before a `--`
    // (only paths, or a bare `--`) is an error, like git's "Needed a single
    // revision".
    for args in [
        ["rev-parse", "--verify", "--", "file"].as_slice(),
        ["rev-parse", "--verify", "--"].as_slice(),
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} (no revision) exits 128: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `--verify <rev> -- <path>` verifies the one revision and prints ONLY its
    // object — never the post-`--` paths.
    let verify_path = run_libra_command(&["rev-parse", "--verify", "HEAD", "--", "file"], p);
    assert_cli_success(&verify_path, "verify with trailing path");
    let lines: Vec<&str> = std::str::from_utf8(&verify_path.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 1, "only the verified object prints: {lines:?}");
    assert!(
        !lines[0].contains("file"),
        "path is not echoed under --verify"
    );
}

#[test]
fn test_rev_parse_short_and_query_with_dashdash() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );

    // `--short` is a SINGLE-REVISION mode (like `--verify`): it prints only the
    // one abbreviated object and never the post-`--` paths.
    let short_path = run_libra_command(&["rev-parse", "--short", "HEAD", "--", "file"], p);
    assert_cli_success(&short_path, "--short HEAD -- file");
    let lines: Vec<&str> = std::str::from_utf8(&short_path.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 1, "--short prints only the object: {lines:?}");
    assert!(!lines[0].contains("file"));

    // `--short` requires EXACTLY one revision: zero (bare `--`) or more than one
    // is an error (exit 128).
    for args in [
        ["rev-parse", "--short", "--"].as_slice(),
        ["rev-parse", "--short", "HEAD", "feature"].as_slice(),
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} is not a single revision: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Repository-query modes still print their value, THEN the `--`, when a
    // separator is present (git emits both).
    let toplevel_dd = run_libra_command(&["rev-parse", "--show-toplevel", "--"], p);
    assert_cli_success(&toplevel_dd, "--show-toplevel --");
    let lines: Vec<&str> = std::str::from_utf8(&toplevel_dd.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(lines.len(), 2, "query value + separator: {lines:?}");
    assert_eq!(lines[1], "--");
}

#[test]
fn test_rev_parse_default_with_dashdash() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let sha = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "rev-parse --default --");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // `--default` supplies the revision when there are no revision args before the
    // separator — even with paths after `--` (matching git).
    assert_eq!(
        lines(&["rev-parse", "--default", "HEAD", "--", "file"]),
        vec![sha.clone(), "--".to_string(), "file".to_string()]
    );
    assert_eq!(
        lines(&[
            "rev-parse",
            "--revs-only",
            "--default",
            "HEAD",
            "--",
            "file"
        ]),
        vec![sha.clone()]
    );
    assert_eq!(
        lines(&["rev-parse", "--no-revs", "--default", "HEAD", "--", "file"]),
        vec!["--".to_string(), "file".to_string()]
    );

    // `--default` with a bare trailing `--` (no paths): the default resolves and
    // the `--` still prints.
    assert_eq!(
        lines(&["rev-parse", "--default", "HEAD", "--"]),
        vec![sha.clone(), "--".to_string()]
    );
}

// ── RV-01: `:<path>` / `:<n>:<path>` index-path specs (M-IDX I1–I8) ──

/// Assert a failing rev-parse produced `LBR-CLI-003` (exit 129) with the
/// expected explanation substring in stderr.
fn assert_invalid_index_spec(repo: &std::path::Path, spec: &str, explanation: &str) {
    let output = run_libra_command(&["rev-parse", spec], repo);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(129), "{spec}: {stderr}");
    assert_eq!(report.error_code, "LBR-CLI-003", "{spec}: {stderr}");
    assert!(
        stderr.contains(explanation),
        "{spec}: expected {explanation:?} in stderr: {stderr}"
    );
}

#[test]
fn test_rev_parse_index_path_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // I1: `:foo` returns the INDEX blob even when the worktree moved on.
    fs::write(p.join("tracked.txt"), "index version\n").expect("restage tracked.txt");
    let add = run_libra_command(&["add", "tracked.txt"], p);
    assert_cli_success(&add, "re-stage tracked.txt");
    let index_oid = run_libra_command(&["rev-parse", ":tracked.txt"], p);
    assert_cli_success(&index_oid, "I1 rev-parse :tracked.txt");
    let index_oid = String::from_utf8_lossy(&index_oid.stdout)
        .trim()
        .to_string();
    fs::write(p.join("tracked.txt"), "worktree version\n").expect("dirty worktree");
    let i1 = run_libra_command(&["rev-parse", ":tracked.txt"], p);
    assert_cli_success(&i1, "I1 rev-parse :tracked.txt (dirty worktree)");
    assert_eq!(
        String::from_utf8_lossy(&i1.stdout).trim(),
        index_oid,
        "I1: :tracked.txt must keep returning the index blob after a worktree edit"
    );
    // The returned OID is really the staged content, not the worktree edit.
    let blob = run_libra_command(&["cat-file", "-p", &index_oid], p);
    assert_cli_success(&blob, "I1 cat-file staged blob");
    assert_eq!(
        String::from_utf8_lossy(&blob.stdout),
        "index version\n",
        "I1: the resolved object must hold the INDEX content"
    );

    // I2: `--verify :foo` succeeds and prints the same OID.
    let i2 = run_libra_command(&["rev-parse", "--verify", ":tracked.txt"], p);
    assert_cli_success(&i2, "I2 rev-parse --verify :tracked.txt");
    assert_eq!(String::from_utf8_lossy(&i2.stdout).trim(), index_oid);

    // I3: `:0:foo` is `:foo`.
    let i3 = run_libra_command(&["rev-parse", ":0:tracked.txt"], p);
    assert_cli_success(&i3, "I3 rev-parse :0:tracked.txt");
    assert_eq!(String::from_utf8_lossy(&i3.stdout).trim(), index_oid);

    // I5: nested paths.
    fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    fs::write(p.join("sub").join("s.txt"), "nested\n").expect("write sub/s.txt");
    let add = run_libra_command(&["add", "sub/s.txt"], p);
    assert_cli_success(&add, "add sub/s.txt");
    let commit = run_libra_command(&["commit", "-m", "add nested", "--no-verify"], p);
    assert_cli_success(&commit, "commit nested path");
    let i5 = run_libra_command(&["rev-parse", ":sub/s.txt"], p);
    assert_cli_success(&i5, "I5 rev-parse :sub/s.txt");
    let head_path = run_libra_command(&["rev-parse", "HEAD:sub/s.txt"], p);
    assert_cli_success(&head_path, "I5 rev-parse HEAD:sub/s.txt");
    assert_eq!(
        String::from_utf8_lossy(&i5.stdout).trim(),
        String::from_utf8_lossy(&head_path.stdout).trim(),
        "I5: :sub/s.txt and HEAD:sub/s.txt must resolve the same blob"
    );

    // I6: `./` / `../` resolve relative to the CURRENT directory.
    let sub = p.join("sub");
    let i6_here = run_libra_command(&["rev-parse", ":./s.txt"], &sub);
    assert_cli_success(&i6_here, "I6 rev-parse :./s.txt from sub/");
    assert_eq!(
        String::from_utf8_lossy(&i6_here.stdout).trim(),
        String::from_utf8_lossy(&i5.stdout).trim(),
        "I6: :./s.txt from sub/ must resolve sub/s.txt"
    );
    let i6_up = run_libra_command(&["rev-parse", ":../tracked.txt"], &sub);
    assert_cli_success(&i6_up, "I6 rev-parse :../tracked.txt from sub/");
    assert_eq!(
        String::from_utf8_lossy(&i6_up.stdout).trim(),
        index_oid,
        "I6: :../tracked.txt from sub/ must resolve tracked.txt"
    );

    // I7: a path absent from the index is LBR-CLI-003 / exit 129.
    assert_invalid_index_spec(p, ":not-in-index.txt", "is not in the index");

    // I4: `:1:` / `:2:` / `:3:` return the matching conflict stages.
    let blob_oid = |content: &str| -> String {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, content);
        assert_cli_success(&out, "hash-object -w --stdin");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let stages = [
        (1, blob_oid("stage 1\n"), "stage 1\n"),
        (2, blob_oid("stage 2\n"), "stage 2\n"),
        (3, blob_oid("stage 3\n"), "stage 3\n"),
    ];
    {
        use git_internal::{
            hash::HashKind,
            internal::index::{Index, IndexEntry},
        };
        let index_path = p.join(".libra/index");
        let mut index =
            Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index");
        for (stage, oid, content) in &stages {
            let hash: ObjectHash = oid.parse().expect("stage blob oid");
            let mut entry =
                IndexEntry::new_from_blob("conflict.txt".to_string(), hash, content.len() as u32);
            entry.flags.stage = *stage;
            index.add(entry);
        }
        index
            .save_with_hash_kind(HashKind::Sha1, &index_path)
            .expect("save conflicted index");
    }
    for (stage, oid, _) in &stages {
        let spec = format!(":{stage}:conflict.txt");
        let out = run_libra_command(&["rev-parse", &spec], p);
        assert_cli_success(&out, &format!("I4 rev-parse {spec}"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            *oid,
            "I4: {spec} must return the stage-{stage} blob"
        );
    }

    // I8: stage 0 missing but higher stages present → LBR-CLI-003 with the
    // stage-0 explanation.
    assert_invalid_index_spec(p, ":conflict.txt", "in the index, but not at stage 0");
}

#[test]
fn test_cat_file_and_show_accept_index_path() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("tracked.txt"), "index content\n").expect("restage tracked.txt");
    let add = run_libra_command(&["add", "tracked.txt"], p);
    assert_cli_success(&add, "re-stage tracked.txt");

    let cat = run_libra_command(&["cat-file", "-p", ":tracked.txt"], p);
    assert_cli_success(&cat, "cat-file -p :tracked.txt");
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout),
        "index content\n",
        "cat-file -p :tracked.txt must print the index content"
    );

    let show = run_libra_command(&["show", ":tracked.txt"], p);
    assert_cli_success(&show, "show :tracked.txt");
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("index content\n"),
        "show :tracked.txt must print the index content: {}",
        String::from_utf8_lossy(&show.stdout)
    );
}

// ── RV-02: `:/<regex>` and `<rev>^{/<regex>}` message search (M-MSG M1–M9) ──

#[test]
fn test_rev_parse_message_search_matrix() {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let p = repo.path();

    // Controlled dates keep the newest-first walk deterministic:
    //   t1 "base: no match"          (main, root)
    //   t2 "common-old"              (main)
    //   t3 "side-only !boom marker"  (side branch from t1; not on main)
    //   t4 "common-new"              (main, HEAD)
    let commit = |file: &str, content: &str, message: &str, stamp: &str| {
        fs::write(p.join(file), content).expect("write commit file");
        let add = run_libra_command(&["add", file], p);
        assert_cli_success(&add, &format!("add {file}"));
        let env = [("GIT_COMMITTER_DATE", stamp), ("GIT_AUTHOR_DATE", stamp)];
        let out = run_libra_command_with_env(&["commit", "-m", message, "--no-verify"], p, &env);
        assert_cli_success(&out, &format!("commit {message}"));
    };
    let oid_of = |spec: &str| -> String {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, &format!("rev-parse {spec}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    commit(
        "base.txt",
        "base\n",
        "base: no match",
        "2020-01-01T00:00:00Z",
    );
    let base = oid_of("HEAD");
    commit("old.txt", "old\n", "common-old", "2020-01-02T00:00:00Z");
    let common_old = oid_of("HEAD");
    let branch = run_libra_command(&["branch", "side"], p);
    assert_cli_success(&branch, "branch side");
    commit(
        "side.txt",
        "side\n",
        "side-only !boom marker",
        "2020-01-03T00:00:00Z",
    );
    let side_tip = oid_of("HEAD");
    let switch = run_libra_command(&["switch", "main"], p);
    assert_cli_success(&switch, "switch back to main");
    commit("new.txt", "new\n", "common-new", "2020-01-04T00:00:00Z");
    let common_new = oid_of("HEAD");
    assert_ne!(base, common_old);
    assert_ne!(common_old, side_tip);
    assert_ne!(side_tip, common_new);

    // M1 / M2: newer of the two matching commits wins for `:/` and `^{/}`.
    assert_eq!(oid_of(":/common"), common_new, "M1: :/common");
    assert_eq!(oid_of("HEAD^{/common}"), common_new, "M2: HEAD^{{/common}}");

    // M3: `!-` negates: the newest commit whose message does NOT match.
    assert_eq!(oid_of(":/!-common"), side_tip, "M3: :/!-common");

    // M4: `!!` keeps a literal leading `!` in the pattern.
    assert_eq!(oid_of(":/!!boom"), side_tip, "M4: :/!!boom");

    // M5: a bare leading `!` is an error.
    assert_invalid_index_spec(p, ":/!x", "leading '!'");
    // M6: an invalid regex is an error.
    assert_invalid_index_spec(p, ":/(unclosed", "invalid message-search pattern");
    // M7: no matching commit is an error.
    assert_invalid_index_spec(p, ":/no-such-message-anywhere", "invalid reference");

    // M8: a commit reachable only from a non-current branch is findable.
    assert_eq!(
        oid_of(":/side-only"),
        side_tip,
        "M8: :/side-only must find the side-branch-only commit from main"
    );

    // M9: the result is a commit-ish usable by `log` and `show`.
    let log = run_libra_command(&["log", ":/common"], p);
    assert_cli_success(&log, "M9 log :/common");
    assert!(
        String::from_utf8_lossy(&log.stdout).contains(&common_new),
        "M9: log :/common must print the newer matching commit: {}",
        String::from_utf8_lossy(&log.stdout)
    );
    let show = run_libra_command(&["show", ":/common"], p);
    assert_cli_success(&show, "M9 show :/common");
    assert!(
        String::from_utf8_lossy(&show.stdout).contains(&common_new),
        "M9: show :/common must print the newer matching commit: {}",
        String::from_utf8_lossy(&show.stdout)
    );
}

#[test]
fn test_rev_parse_resolves_describe_suffix() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let short = &c1[..8];
    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "tag v1");

    // A second commit for the literal-precedence case.
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1: `<tag>-<count>-g<abbrev>` names the abbreviated commit.
    assert_eq!(resolve(&format!("v1-1-g{short}")), c1, "AC1");

    // AC2: the count may contain hex letters and the trailing id may be full.
    assert_eq!(resolve(&format!("x-1a-g{c1}")), c1, "AC2");

    // AC3: an existing ref with that exact name wins over the suffix parse.
    assert_cli_success(
        &run_libra_command(&["branch", &format!("v1-1-g{short}"), &c2], p),
        "branch with a describe-shaped name",
    );
    assert_eq!(
        resolve(&format!("v1-1-g{short}")),
        c2,
        "AC3: the literal branch wins"
    );
}

#[test]
fn describe_suffix_missing_and_ambiguous() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let fails = |spec: &str, label: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert!(!out.status.success(), "{label}: '{spec}' must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
            "{label}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // AC1/AC2/AC6/AC7: missing, non-hex and too-short suffixes all fail.
    fails("x-1-g00000000", "AC1");
    fails("x-1-g0000000000000000000000000000000000000000", "AC2");
    fails("x-1-gzzzzzzzz", "AC6");
    fails(&format!("x-1-g{}", &c1[..3]), "AC7");
}

#[test]
fn describe_suffix_tag_object() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "v1", "v1"], p),
        "annotated v1",
    );
    let tag_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/v1"], p).stdout)
            .trim()
            .to_string();
    let commit_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(tag_oid, commit_oid, "the annotated tag is its own object");
    let short = &tag_oid[..8];

    let resolve = |spec: &str| run_libra_command(&["rev-parse", spec], p);

    // AC1: the abbreviated suffix resolves to the TAG OBJECT, not its commit.
    let out = resolve(&format!("x-1-g{short}"));
    assert_cli_success(&out, "AC1: abbreviated tag object");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        tag_oid,
        "AC1: the tag object itself, unpeeled"
    );

    // AC2: same for the full object id.
    let out = resolve(&format!("x-1-g{tag_oid}"));
    assert_cli_success(&out, "AC2: full tag object");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        tag_oid,
        "AC2: the tag object itself, unpeeled"
    );
}

#[test]
fn describe_suffix_blob_and_tree_objects() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let blob = rev("HEAD:f.txt");
    let tree = rev("HEAD^{tree}");
    assert!(
        !blob.is_empty() && !tree.is_empty() && blob != tree,
        "fixture ids"
    );

    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix resolution");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: blob suffixes (abbreviated and full).
    assert_eq!(resolve(&format!("x-1-g{}", &blob[..8])), blob, "AC1");
    assert_eq!(resolve(&format!("x-1-g{blob}")), blob, "AC2");

    // AC3/AC4: tree suffixes (abbreviated and full).
    assert_eq!(resolve(&format!("x-1-g{}", &tree[..8])), tree, "AC3");
    assert_eq!(resolve(&format!("x-1-g{tree}")), tree, "AC4");
}

#[test]
fn describe_suffix_inside_the_tags_namespace() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    let short = &c1[..8];
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix in the tags namespace");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: a `tags/`-prefixed describe suffix resolves to the commit.
    assert_eq!(resolve(&format!("tags/x-1-g{short}")), c1, "AC1");
    assert_eq!(resolve(&format!("tags/x-1-g{c1}")), c1, "AC2");

    // AC3: a literal tag with that exact name wins over the suffix parse.
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "t", &format!("tlit-1-g{short}")], p),
        "literal tag",
    );
    let literal = resolve(&format!("tags/tlit-1-g{short}"));
    assert_ne!(
        literal, c1,
        "AC3: the literal tag wins over the suffix object"
    );

    // AC5: the describe atom composes with later revision operators.
    assert_cli_success(
        &run_libra_command(&["tag", "v-parent"], p),
        "tag for the parented commit",
    );
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(
        resolve(&format!("tags/x-1-g{head}~1")),
        c1,
        "AC5: the suffix atom is peeled one commit back"
    );

    // AC7: the complete-name lookup also reaches remote-tracking branches.
    let remote_dir = tempfile::tempdir().expect("remote root");
    let remote_path = remote_dir.path().join("tags-remote");
    std::fs::create_dir_all(&remote_path).expect("mkdir remote");
    assert_cli_success(&run_libra_command(&["init"], &remote_path), "init remote");
    run_libra_command(&["config", "set", "user.name", "t"], &remote_path);
    run_libra_command(&["config", "set", "user.email", "t@t"], &remote_path);
    std::fs::write(remote_path.join("g.txt"), "g\n").expect("write g");
    assert_cli_success(
        &run_libra_command(&["add", "g.txt"], &remote_path),
        "stage g",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sc", "--no-verify"], &remote_path),
        "commit sc",
    );
    let sc =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &remote_path).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", &format!("dwr-1-g{short}"), &sc], &remote_path),
        "branch with a describe-shaped name on the remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "tags",
                remote_path.to_str().expect("remote"),
            ],
            p,
        ),
        "add the tags remote",
    );
    assert_cli_success(&run_libra_command(&["fetch", "tags"], p), "fetch tags");
    assert_eq!(
        resolve(&format!("tags/dwr-1-g{short}")),
        sc,
        "AC7: the remote-tracking branch wins the complete-name lookup"
    );

    // AC6: a local branch literally named `tags/<describe>` is found by the
    // complete-name lookup before the suffix parse.
    assert_cli_success(
        &run_libra_command(&["branch", &format!("tags/dw-1-g{short}"), &c1], p),
        "literal branch",
    );
    assert_eq!(
        resolve(&format!("tags/dw-1-g{short}")),
        c1,
        "AC6: the complete-name branch lookup wins"
    );
}

#[test]
fn describe_suffix_inside_the_heads_namespace() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let short = &c1[..8];
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix in the heads namespace");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: `heads/`-prefixed describe suffixes resolve to the commit.
    assert_eq!(resolve(&format!("heads/x-1-g{short}")), c1, "AC1");
    assert_eq!(resolve(&format!("heads/x-1-g{c1}")), c1, "AC2");

    // AC3: a literal local branch with that exact name wins.
    assert_cli_success(
        &run_libra_command(&["branch", &format!("blit-1-g{short}"), &c1], p),
        "literal branch",
    );
    assert_eq!(
        resolve(&format!("heads/blit-1-g{short}")),
        c1,
        "AC3: the literal branch wins"
    );

    // AC5: a lightweight tag with that complete name is found for a commit the
    // branch does not point at.
    assert_cli_success(
        &run_libra_command(&["tag", &format!("dw-1-g{short}")], p),
        "lightweight tag",
    );
    assert_eq!(
        resolve(&format!("heads/dw-1-g{short}")),
        c1,
        "AC5: the complete-name tag lookup wins"
    );
}

#[test]
fn describe_suffix_inside_the_remotes_namespace() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let short = &c1[..8];
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix in the remotes namespace");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: `remotes/`-prefixed describe suffixes resolve to the commit.
    assert_eq!(resolve(&format!("remotes/x-1-g{short}")), c1, "AC1");
    assert_eq!(resolve(&format!("remotes/x-1-g{c1}")), c1, "AC2");

    // AC3: an existing remote-tracking ref with that exact name wins.
    let remote_dir = tempfile::tempdir().expect("remote root");
    let remote_path = remote_dir.path().join("origin-remote");
    std::fs::create_dir_all(&remote_path).expect("mkdir remote");
    assert_cli_success(&run_libra_command(&["init"], &remote_path), "init remote");
    run_libra_command(&["config", "set", "user.name", "t"], &remote_path);
    run_libra_command(&["config", "set", "user.email", "t@t"], &remote_path);
    std::fs::write(remote_path.join("g.txt"), "g\\n").expect("write g");
    assert_cli_success(
        &run_libra_command(&["add", "g.txt"], &remote_path),
        "stage g",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sc", "--no-verify"], &remote_path),
        "commit sc",
    );
    let sc =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &remote_path).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", &format!("rlit-1-g{short}"), &sc], &remote_path),
        "describe-shaped branch on the remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                remote_path.to_str().expect("remote"),
            ],
            p,
        ),
        "add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], p), "fetch origin");
    assert_eq!(
        resolve(&format!("remotes/origin/rlit-1-g{short}")),
        sc,
        "AC3: the literal remote-tracking branch wins"
    );
}

#[test]
fn describe_suffix_inside_the_refs_tags_namespace() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let short = &c1[..8];
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix in refs/tags");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: `refs/tags/`-prefixed describe suffixes resolve to the commit.
    assert_eq!(resolve(&format!("refs/tags/x-1-g{short}")), c1, "AC1");
    assert_eq!(resolve(&format!("refs/tags/x-1-g{c1}")), c1, "AC2");

    // AC3: a literal tag with that exact name wins over the suffix parse.
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "t", &format!("rlit-1-g{short}")], p),
        "literal tag",
    );
    assert_ne!(
        resolve(&format!("refs/tags/rlit-1-g{short}")),
        c1,
        "AC3: the literal tag wins"
    );

    // AC5 (updated for SY-14): non-canonical `Branch` rows named `refs/tags/*`
    // are forbidden by SY-14; a literal lightweight tag at `refs/tags/<describe>`
    // pointing to `c2` wins over the describe suffix pointing to `c1`.
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", &format!("dw-1-g{short}"), &c2], p),
        "literal lightweight tag",
    );
    assert_eq!(
        resolve(&format!("refs/tags/dw-1-g{short}")),
        c2,
        "AC5: the literal tag lookup wins over describe suffix"
    );
}

#[test]
fn describe_suffix_inside_the_refs_heads_namespace() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let short = &c1[..8];
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix in refs/heads");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: `refs/heads/`-prefixed describe suffixes resolve to the commit.
    assert_eq!(resolve(&format!("refs/heads/x-1-g{short}")), c1, "AC1");
    assert_eq!(resolve(&format!("refs/heads/x-1-g{c1}")), c1, "AC2");

    // AC3: a literal branch with that exact name wins.
    assert_cli_success(
        &run_libra_command(&["branch", &format!("bl-1-g{short}"), &c1], p),
        "literal branch",
    );
    assert_eq!(
        resolve(&format!("refs/heads/bl-1-g{short}")),
        c1,
        "AC3: the literal branch wins"
    );

    // AC5: a lightweight tag with that complete name is found from `refs/heads`.
    assert_cli_success(
        &run_libra_command(&["tag", &format!("refs/tags/dw-1-g{short}")], p),
        "lightweight tag",
    );
    assert_eq!(
        resolve(&format!("refs/heads/dw-1-g{short}")),
        c1,
        "AC5: the complete-name tag lookup wins"
    );
}

#[test]
fn describe_suffix_inside_the_refs_remotes_namespace() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    std::fs::write(p.join("f.txt"), "two\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let short = &c1[..8];
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix in refs/remotes");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2: `refs/remotes/`-prefixed describe suffixes resolve to the commit.
    assert_eq!(resolve(&format!("refs/remotes/x-1-g{short}")), c1, "AC1");
    assert_eq!(resolve(&format!("refs/remotes/x-1-g{c1}")), c1, "AC2");

    // AC3: an existing remote-tracking ref with that exact name wins.
    let remote_dir = tempfile::tempdir().expect("remote root");
    let remote_path = remote_dir.path().join("origin-remote");
    std::fs::create_dir_all(&remote_path).expect("mkdir remote");
    assert_cli_success(&run_libra_command(&["init"], &remote_path), "init remote");
    run_libra_command(&["config", "set", "user.name", "t"], &remote_path);
    run_libra_command(&["config", "set", "user.email", "t@t"], &remote_path);
    std::fs::write(remote_path.join("g.txt"), "g\n").expect("write g");
    assert_cli_success(
        &run_libra_command(&["add", "g.txt"], &remote_path),
        "stage g",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sc", "--no-verify"], &remote_path),
        "commit sc",
    );
    let sc =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &remote_path).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", &format!("rlit-1-g{short}"), &sc], &remote_path),
        "describe-shaped branch on the remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                remote_path.to_str().expect("remote"),
            ],
            p,
        ),
        "add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], p), "fetch origin");
    assert_eq!(
        resolve(&format!("refs/remotes/origin/rlit-1-g{short}")),
        sc,
        "AC3: the literal remote-tracking branch wins"
    );
}

#[test]
fn describe_suffix_tag_namespace_non_commit_objects() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let blob = rev("HEAD:f.txt");
    let tree = rev("HEAD^{tree}");

    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix for a non-commit object");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // `tags/` accepts blob and tree suffixes (abbreviated and full).
    assert_eq!(resolve(&format!("tags/x-1-g{}", &blob[..8])), blob);
    assert_eq!(resolve(&format!("tags/x-1-g{blob}")), blob);
    assert_eq!(resolve(&format!("tags/x-1-g{}", &tree[..8])), tree);
    assert_eq!(resolve(&format!("tags/x-1-g{tree}")), tree);

    // `refs/tags/` behaves the same way.
    assert_eq!(resolve(&format!("refs/tags/x-1-g{}", &blob[..8])), blob);
    assert_eq!(resolve(&format!("refs/tags/x-1-g{tree}")), tree);
}

#[test]
fn describe_suffix_heads_namespace_non_commit_objects() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let blob = rev("HEAD:f.txt");
    let tree = rev("HEAD^{tree}");

    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix for a non-commit object");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // `heads/` accepts blob and tree suffixes (abbreviated and full).
    assert_eq!(resolve(&format!("heads/x-1-g{}", &blob[..8])), blob);
    assert_eq!(resolve(&format!("heads/x-1-g{blob}")), blob);
    assert_eq!(resolve(&format!("heads/x-1-g{}", &tree[..8])), tree);
    assert_eq!(resolve(&format!("heads/x-1-g{tree}")), tree);

    // `refs/heads/` behaves the same way.
    assert_eq!(resolve(&format!("refs/heads/x-1-g{}", &blob[..8])), blob);
    assert_eq!(resolve(&format!("refs/heads/x-1-g{tree}")), tree);
}

#[test]
fn describe_suffix_remotes_namespace_non_commit_objects() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let blob = rev("HEAD:f.txt");
    let tree = rev("HEAD^{tree}");

    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix for a non-commit object");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // `remotes/` accepts blob and tree suffixes (abbreviated and full).
    assert_eq!(resolve(&format!("remotes/x-1-g{}", &blob[..8])), blob);
    assert_eq!(resolve(&format!("remotes/x-1-g{blob}")), blob);
    assert_eq!(resolve(&format!("remotes/x-1-g{}", &tree[..8])), tree);
    assert_eq!(resolve(&format!("remotes/x-1-g{tree}")), tree);

    // `refs/remotes/` behaves the same way.
    assert_eq!(resolve(&format!("refs/remotes/x-1-g{}", &blob[..8])), blob);
    assert_eq!(resolve(&format!("refs/remotes/x-1-g{tree}")), tree);
}

#[test]
fn describe_suffix_refs_namespaces_accept_non_commit_objects() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempfile::tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init");
    run_libra_command(&["config", "set", "user.name", "t"], p);
    run_libra_command(&["config", "set", "user.email", "t@t"], p);
    std::fs::write(p.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let blob = rev("HEAD:f.txt");
    let tree = rev("HEAD^{tree}");
    let resolve = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], p);
        assert_cli_success(&out, "describe suffix for a non-commit object");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // The remaining `refs/`-qualified namespaces behave like their short forms.
    for prefix in ["refs/tags/", "refs/heads/", "refs/remotes/"] {
        assert_eq!(resolve(&format!("{prefix}x-1-g{}", &blob[..8])), blob);
        assert_eq!(resolve(&format!("{prefix}x-1-g{}", &tree[..8])), tree);
    }
}

/// PM-05: `--short` abbreviates a full-length oid that is not in the object
/// store, and lengthens until no OTHER object shares the prefix.
#[test]
fn rev_parse_short_abbreviates_absent_full_oid() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    // Two stored blobs share the `1c5a` prefix; U is a blob oid that is absent.
    for body in [
        "ambiguity fixture blob 307\n",
        "ambiguity fixture blob 367\n",
    ] {
        let out =
            run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], repo.path(), body);
        assert_cli_success(&out, "write ambiguity blob");
    }
    let absent = "d1dac3c4cf349b414147a37961aed67bd3ae0f8c";

    // AC1: the default length is 7.
    let out = run_libra_command(&["rev-parse", "--short", absent], repo.path());
    assert_cli_success(&out, "AC1");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "d1dac3c\n", "AC1");

    // AC2: starting at 4 lengthens to 5 because two objects share `1c5a`.
    let out = run_libra_command(
        &[
            "rev-parse",
            "--short=4",
            "1c5a000000000000000000000000000000000000",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "AC2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1c5a0\n", "AC2");

    // AC3: `--verify --short` accepts the absent full oid too.
    let out = run_libra_command(&["rev-parse", "--verify", "--short", absent], repo.path());
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "d1dac3c\n", "AC3");

    // AC8: an object that IS present still lengthens past a shared prefix.
    let out = run_libra_command(
        &[
            "rev-parse",
            "--short=4",
            "1c5ab359df64c2b76ea748b81060685d892f0add",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "AC8");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1c5ab\n", "AC8");
}

/// PM-05: SHA-256 abbreviations, a 40-hex id in a SHA-256 repo, and the two
/// rejection paths.
#[test]
fn rev_parse_short_rejects_invalid_specs() {
    // AC4: a 64-hex absent oid abbreviates under SHA-256.
    let repo = tempdir().expect("failed to create repository root");
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], repo.path()),
        "init sha256",
    );
    run_libra_command(&["config", "set", "user.name", "t"], repo.path());
    run_libra_command(&["config", "set", "user.email", "t@t"], repo.path());
    let written = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        repo.path(),
        "pre simple\n",
    );
    assert_cli_success(&written, "write sha256 blob");
    let u256 = String::from_utf8_lossy(&written.stdout).trim().to_string();
    assert!(u256.starts_with("ee9c708"), "fixture oid: {u256}");
    let loose = repo
        .path()
        .join(".libra")
        .join("objects")
        .join(&u256[..2])
        .join(&u256[2..]);
    std::fs::remove_file(&loose).expect("delete the loose blob");
    let out = run_libra_command(&["rev-parse", "--short", &u256], repo.path());
    assert_cli_success(&out, "AC4");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ee9c708\n", "AC4");

    // AC5: a 40-hex id is not a full-length id in a SHA-256 repository.
    let out = run_libra_command(
        &[
            "rev-parse",
            "--short",
            "d1dac3c4cf349b414147a37961aed67bd3ae0f8c",
        ],
        repo.path(),
    );
    assert!(!out.status.success(), "AC5 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "AC5 code"
    );

    // AC6/AC7: unresolvable names and ambiguous short prefixes fail.
    let sha1 = tempdir().expect("failed to create repository root");
    init_repo_via_cli(sha1.path());
    for body in [
        "ambiguity fixture blob 307\n",
        "ambiguity fixture blob 367\n",
    ] {
        let out =
            run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], sha1.path(), body);
        assert_cli_success(&out, "write ambiguity blob");
    }
    for spec in ["nosuchref", "1c5a"] {
        let out = run_libra_command(&["rev-parse", "--short", spec], sha1.path());
        assert!(!out.status.success(), "{spec} must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
            "{spec} code"
        );
    }
}

/// PM-06: `--show-object-format[=<mode>]`.
#[test]
fn rev_parse_show_object_format_modes() {
    let sha1 = tempdir().expect("failed to create repository root");
    init_repo_via_cli(sha1.path());
    // AC1: the default mode reports the storage hash.
    let out = run_libra_command(&["rev-parse", "--show-object-format"], sha1.path());
    assert_cli_success(&out, "AC1");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "sha1\n", "AC1");

    // AC6: `compat` prints a single empty line.
    let out = run_libra_command(&["rev-parse", "--show-object-format=compat"], sha1.path());
    assert_cli_success(&out, "AC6");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\n", "AC6");

    // AC7: unknown modes are usage errors.
    let out = run_libra_command(&["rev-parse", "--show-object-format=bogus"], sha1.path());
    assert!(!out.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC7 code"
    );

    // AC8: the JSON envelope carries exactly {mode, input, value}.
    let out = run_libra_command(
        &["--json", "rev-parse", "--show-object-format"],
        sha1.path(),
    );
    assert_cli_success(&out, "AC8");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("AC8 JSON");
    assert_eq!(
        json["data"],
        serde_json::json!({"mode": "show_object_format", "input": null, "value": "sha1"}),
        "AC8 data"
    );

    // AC2–AC5: a SHA-256 repository reports its format in every mode.
    let sha256 = tempdir().expect("failed to create repository root");
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], sha256.path()),
        "init sha256",
    );
    for args in [
        vec!["rev-parse", "--show-object-format"],
        vec!["rev-parse", "--show-object-format=storage"],
        vec!["rev-parse", "--show-object-format=input"],
        vec!["rev-parse", "--show-object-format=output"],
    ] {
        let out = run_libra_command(&args, sha256.path());
        assert_cli_success(&out, &format!("{args:?}"));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "sha256\n", "{args:?}");
    }
}

#[test]
fn triple_dot_merge_base() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = run_libra_command(&["rev-parse", "HEAD"], p);
    let base = String::from_utf8_lossy(&base.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["branch", "a"], p), "branch a");
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "checkout a");
    std::fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-gpg-sign"], p),
        "commit A",
    );
    let a = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back main");
    assert_cli_success(&run_libra_command(&["branch", "b"], p), "branch b");
    assert_cli_success(&run_libra_command(&["checkout", "b"], p), "checkout b");
    std::fs::write(p.join("b.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-gpg-sign"], p),
        "commit B",
    );
    let b = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "back a");
    let expected = format!("{b}\n{a}\n^{base}\n");
    let out = run_libra_command(&["rev-parse", "a...b"], p);
    assert_cli_success(&out, "a...b");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    assert_cli_success(&run_libra_command(&["checkout", "b"], p), "b for a...");
    let out = run_libra_command(&["rev-parse", "a..."], p);
    assert_cli_success(&out, "a...");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    assert_cli_success(&run_libra_command(&["checkout", "a"], p), "a for ...b");
    let out = run_libra_command(&["rev-parse", "...b"], p);
    assert_cli_success(&out, "...b");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    // Criss-cross: A=[X,Y], B=[Y,X], so both X and Y are best merge bases.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "x"], p), "branch x");
    assert_cli_success(&run_libra_command(&["branch", "y"], p), "branch y");
    assert_cli_success(&run_libra_command(&["checkout", "x"], p), "checkout x");
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "x.txt"], p), "add x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "X", "--no-gpg-sign"], p),
        "commit X",
    );
    let x = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["checkout", "y"], p), "checkout y");
    std::fs::write(p.join("y.txt"), "y\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "y.txt"], p), "add y");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Y", "--no-gpg-sign"], p),
        "commit Y",
    );
    let y = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "x"], p),
        "checkout x again",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "-m", "A", "y"], p),
        "merge A",
    );
    let a = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "y"], p),
        "checkout y again",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "-m", "B", &x], p),
        "merge B",
    );
    let b = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let spec = format!("{a}...{b}");
    let out = run_libra_command(&["rev-parse", &spec], p);
    assert_cli_success(&out, "criss-cross triple dot");
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines.remove(0), b);
    assert_eq!(lines.remove(0), a);
    lines.sort();
    let mut expected_bases = vec![format!("^{x}"), format!("^{y}")];
    expected_bases.sort();
    assert_eq!(lines, expected_bases);
}

// ---------------------------------------------------------------------------
// Issue #1053 I1053-01: `rev-parse --git-path <path>`
// ---------------------------------------------------------------------------

fn normalize_joined_path(base: &Path, rel: &str) -> std::path::PathBuf {
    use std::path::Component;
    let joined = base.join(rel);
    let mut normalized = std::path::PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn assert_git_path_rejected(cwd: &Path, args: &[&str], also_check_json: bool) {
    let out = run_libra_command(args, cwd);
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129 for {args:?}, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout on rejection for {args:?}, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002 in stderr for {args:?}, got:\n{stderr}"
    );

    if also_check_json {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        let json_out = run_libra_command(&json_args, cwd);
        assert_eq!(
            json_out.status.code(),
            Some(129),
            "expected exit 129 for {json_args:?}, stderr={}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        assert!(
            json_out.stdout.is_empty(),
            "expected empty stdout on JSON rejection for {json_args:?}, got: {}",
            String::from_utf8_lossy(&json_out.stdout)
        );
        let report: serde_json::Value = serde_json::from_slice(&json_out.stderr)
            .expect("stderr must contain a JSON error envelope");
        assert_eq!(report["ok"], false);
        assert_eq!(report["error_code"], "LBR-CLI-002");
    }
}

#[test]
fn rev_parse_issue1053_root_exit() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--git-path", "objects/ab/cdef"], repo.path());
    assert_cli_success(&out, "rev-parse --git-path objects/ab/cdef at root");
}

#[test]
fn rev_parse_issue1053_root_absolute() {
    let repo = create_committed_repo_via_cli();
    let repo_canon = fs::canonicalize(repo.path()).expect("canonicalize repo");
    let out = run_libra_command(&["rev-parse", "--git-path", "objects/ab/cdef"], repo.path());
    assert_cli_success(&out, "rev-parse --git-path objects/ab/cdef");
    let rel = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let resolved = normalize_joined_path(&repo_canon, &rel);
    assert_eq!(
        resolved,
        repo_canon.join(".libra/objects/ab/cdef"),
        "absolutized --git-path output must match fixture layout"
    );
}

#[test]
fn rev_parse_issue1053_root_relative() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--git-path", "objects/ab/cdef"], repo.path());
    assert_cli_success(&out, "rev-parse --git-path objects/ab/cdef");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        ".libra/objects/ab/cdef\n"
    );
}

#[test]
fn rev_parse_issue1053_subdir_path() {
    let repo = create_committed_repo_via_cli();
    let sub = repo.path().join("sub");
    fs::create_dir_all(&sub).expect("create subdir");
    let out = run_libra_command(&["rev-parse", "--git-path", "objects/ab/cdef"], &sub);
    assert_cli_success(&out, "rev-parse --git-path objects/ab/cdef from subdir");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "../.libra/objects/ab/cdef\n"
    );
}

#[test]
fn rev_parse_issue1053_no_creation() {
    let repo = create_committed_repo_via_cli();
    let target = repo.path().join(".libra/objects/de/adbeef00");
    assert!(!target.exists());
    let out = run_libra_command(
        &["rev-parse", "--git-path", "objects/de/adbeef00"],
        repo.path(),
    );
    assert_cli_success(&out, "rev-parse --git-path nonexistent object");
    assert!(
        !target.exists(),
        "--git-path must not create the queried path"
    );
}

#[test]
fn rev_parse_issue1053_linked_objects() {
    let repo = create_committed_repo_via_cli();
    let wt_parent = tempdir().unwrap();
    let wt_dir = wt_parent.path().join("linked-wt");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt-obj",
                "--path",
                wt_dir.to_str().unwrap(),
            ],
            repo.path(),
        ),
        "worktree add wt-obj",
    );

    let out = run_libra_command(&["rev-parse", "--git-path", "objects/ab/cdef"], &wt_dir);
    assert_cli_success(&out, "linked worktree --git-path objects/ab/cdef");
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        !printed.starts_with('/'),
        "linked worktree --git-path output must be relative to cwd, got: {printed}"
    );
    let wt_canon = fs::canonicalize(&wt_dir).expect("canonicalize wt");
    let repo_canon = fs::canonicalize(repo.path()).expect("canonicalize main repo");
    assert_eq!(
        normalize_joined_path(&wt_canon, &printed),
        repo_canon.join(".libra/objects/ab/cdef")
    );
}

#[test]
fn rev_parse_issue1053_linked_index() {
    let repo = create_committed_repo_via_cli();
    let wt_parent = tempdir().unwrap();
    let wt_dir = wt_parent.path().join("linked-wt");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt-idx",
                "--path",
                wt_dir.to_str().unwrap(),
            ],
            repo.path(),
        ),
        "worktree add wt-idx",
    );

    let gd_out = run_libra_command(&["rev-parse", "--absolute-git-dir"], &wt_dir);
    assert_cli_success(&gd_out, "linked worktree --absolute-git-dir");
    let linked_gitdir = std::path::PathBuf::from(String::from_utf8_lossy(&gd_out.stdout).trim());
    let main_gitdir = libra_core::utils::util::normalize_canonical_path(
        fs::canonicalize(repo.path().join(".libra")).expect("canonicalize main"),
    );
    assert_ne!(
        linked_gitdir, main_gitdir,
        "linked worktree must have its own private gitdir"
    );

    let out = run_libra_command(&["rev-parse", "--git-path", "index"], &wt_dir);
    assert_cli_success(&out, "linked worktree --git-path index");
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        !printed.starts_with('/'),
        "linked worktree --git-path index must be relative to cwd, got: {printed}"
    );
    let wt_canon = libra_core::utils::util::normalize_canonical_path(
        fs::canonicalize(&wt_dir).expect("canonicalize wt"),
    );
    assert_eq!(
        normalize_joined_path(&wt_canon, &printed),
        linked_gitdir.join("index")
    );
}

#[test]
fn rev_parse_issue1053_linked_hooks() {
    let repo = create_committed_repo_via_cli();
    let wt_parent = tempdir().unwrap();
    let wt_dir = wt_parent.path().join("linked-wt");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt-hooks",
                "--path",
                wt_dir.to_str().unwrap(),
            ],
            repo.path(),
        ),
        "worktree add wt-hooks",
    );

    let out = run_libra_command(&["rev-parse", "--git-path", "hooks/pre-commit"], &wt_dir);
    assert_cli_success(&out, "linked worktree --git-path hooks/pre-commit");
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        !printed.starts_with('/'),
        "linked worktree --git-path hooks/pre-commit must be relative to cwd, got: {printed}"
    );
    let wt_canon = libra_core::utils::util::normalize_canonical_path(
        fs::canonicalize(&wt_dir).expect("canonicalize wt"),
    );
    let repo_canon = libra_core::utils::util::normalize_canonical_path(
        fs::canonicalize(repo.path()).expect("canonicalize main repo"),
    );
    assert_eq!(
        normalize_joined_path(&wt_canon, &printed),
        repo_canon.join(".libra/hooks/pre-commit")
    );
}

#[test]
fn rev_parse_issue1053_index_path() {
    let repo = create_committed_repo_via_cli();
    let repo_canon = fs::canonicalize(repo.path()).expect("canonicalize repo");
    let out = run_libra_command(&["rev-parse", "--git-path", "index"], repo.path());
    assert_cli_success(&out, "main worktree --git-path index");
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(
        normalize_joined_path(&repo_canon, &printed),
        repo_canon.join(".libra/index")
    );
}

#[test]
fn rev_parse_issue1053_index_missing() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let index_file = repo.path().join(".libra/index");
    let _ = fs::remove_file(&index_file);
    assert!(!index_file.exists());
    let out = run_libra_command(&["rev-parse", "--git-path", "index"], repo.path());
    assert_cli_success(&out, "--git-path index succeeds even when index is absent");
    assert_eq!(String::from_utf8_lossy(&out.stdout), ".libra/index\n");
}

#[test]
fn rev_parse_issue1053_objects_alone() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--git-path", "objects"], repo.path());
    assert_cli_success(&out, "--git-path objects");
    assert_eq!(String::from_utf8_lossy(&out.stdout), ".libra/objects\n");
}

#[test]
fn rev_parse_issue1053_hooks_alone() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--git-path", "hooks"], repo.path());
    assert_cli_success(&out, "--git-path hooks");
    assert_eq!(String::from_utf8_lossy(&out.stdout), ".libra/hooks\n");
}

#[test]
fn rev_parse_issue1053_absolute_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", "/objects/ab"],
        true,
    );
}

#[test]
fn rev_parse_issue1053_parent_escape_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", "objects/../libra.db"],
        false,
    );
}

#[test]
fn rev_parse_issue1053_parent_reentry_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", "hooks/../objects/x"],
        false,
    );
}

#[test]
fn rev_parse_issue1053_nested_parent_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", "objects/ab/../../HEAD"],
        false,
    );
}

#[test]
fn rev_parse_issue1053_head_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(repo.path(), &["rev-parse", "--git-path", "HEAD"], true);
}

#[test]
fn rev_parse_issue1053_config_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(repo.path(), &["rev-parse", "--git-path", "config"], false);
}

#[test]
fn rev_parse_issue1053_refs_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", "refs/heads/main"],
        false,
    );
}

#[test]
fn rev_parse_issue1053_index_child_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(repo.path(), &["rev-parse", "--git-path", "index/x"], false);
}

#[test]
fn rev_parse_issue1053_dot_only_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(repo.path(), &["rev-parse", "--git-path", "."], false);
}

#[test]
fn rev_parse_issue1053_empty_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(repo.path(), &["rev-parse", "--git-path", ""], false);
}

#[test]
fn rev_parse_issue1053_with_spec_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", "objects", "HEAD"],
        true,
    );
}

#[test]
fn rev_parse_issue1053_dot_segment() {
    let repo = create_committed_repo_via_cli();
    let base = run_libra_command(&["rev-parse", "--git-path", "objects/ab"], repo.path());
    let dot = run_libra_command(&["rev-parse", "--git-path", "./objects/ab"], repo.path());
    assert_cli_success(&base, "--git-path objects/ab");
    assert_cli_success(&dot, "--git-path ./objects/ab");
    assert_eq!(dot.stdout, base.stdout);
}

#[test]
fn rev_parse_issue1053_double_slash() {
    let repo = create_committed_repo_via_cli();
    let base = run_libra_command(&["rev-parse", "--git-path", "objects/ab"], repo.path());
    let dbl = run_libra_command(&["rev-parse", "--git-path", "objects//ab"], repo.path());
    let trail = run_libra_command(&["rev-parse", "--git-path", "objects/ab/"], repo.path());
    assert_cli_success(&base, "--git-path objects/ab");
    assert_cli_success(&dbl, "--git-path objects//ab");
    assert_cli_success(&trail, "--git-path objects/ab/");
    assert_eq!(dbl.stdout, base.stdout);
    assert_eq!(trail.stdout, base.stdout);
}

#[test]
fn rev_parse_issue1053_bare_repo_objects() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.libra");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", bare.to_str().unwrap()], tmp.path()),
        "init --bare",
    );
    let out = run_libra_command(&["rev-parse", "--git-path", "objects/ab"], &bare);
    assert_cli_success(&out, "bare repo --git-path objects/ab");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "objects/ab\n");
}

#[test]
fn rev_parse_issue1053_head_spec_unchanged() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&out, "rev-parse HEAD");
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(oid.len(), 40);
    assert!(oid.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn rev_parse_issue1053_git_dir_unchanged() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--git-dir"], repo.path());
    assert_cli_success(&out, "rev-parse --git-dir");
    let expected = fs::canonicalize(repo.path().join(".libra")).expect("canonicalize .libra");
    let got = fs::canonicalize(String::from_utf8_lossy(&out.stdout).trim())
        .expect("canonicalize --git-dir output");
    assert_eq!(got, expected);
}

#[test]
fn rev_parse_issue1053_json() {
    let repo = create_committed_repo_via_cli();
    let text = run_libra_command(&["rev-parse", "--git-path", "objects/ab/cdef"], repo.path());
    assert_cli_success(&text, "text --git-path");
    let text_val = String::from_utf8_lossy(&text.stdout).trim().to_string();

    let json_out = run_libra_command(
        &["--json", "rev-parse", "--git-path", "objects/ab/cdef"],
        repo.path(),
    );
    assert_cli_success(&json_out, "--json --git-path");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["data"]["mode"], "git_path");
    assert_eq!(json["data"]["input"], "objects/ab/cdef");
    assert_eq!(json["data"]["value"], text_val);

    let machine_out = run_libra_command(
        &["--machine", "rev-parse", "--git-path", "objects/ab/cdef"],
        repo.path(),
    );
    assert_cli_success(&machine_out, "--machine --git-path");
    let machine_str = String::from_utf8_lossy(&machine_out.stdout);
    let lines: Vec<&str> = machine_str.lines().collect();
    assert_eq!(lines.len(), 1, "--machine output must be a single line");
    let parsed: serde_json::Value =
        serde_json::from_str(lines[0]).expect("--machine line must be valid JSON");
    assert_eq!(parsed["data"]["mode"], "git_path");
    assert_eq!(parsed["data"]["value"], text_val);
}

#[test]
fn rev_parse_issue1053_backslash_rejected() {
    let repo = create_committed_repo_via_cli();
    assert_git_path_rejected(
        repo.path(),
        &["rev-parse", "--git-path", r"objects/ab\..\..\libra.db"],
        false,
    );
}

// ---------------------------------------------------------------------------
// Issue #1054 I1054-01: bare `rev-parse` prints nothing (no implicit HEAD)
// ---------------------------------------------------------------------------

#[test]
fn rev_parse_issue1054_bare_stdout() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse"], repo.path());
    assert_cli_success(&out, "bare rev-parse");
    assert!(
        out.stdout.is_empty(),
        "bare rev-parse must produce empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn rev_parse_issue1054_bare_exit() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse"], repo.path());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn rev_parse_issue1054_explicit_head() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&out, "rev-parse HEAD");
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(oid.len(), 40);
    assert!(oid.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn rev_parse_issue1054_git_dir() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--git-dir"], repo.path());
    assert_cli_success(&out, "rev-parse --git-dir");
    let expected = fs::canonicalize(repo.path().join(".libra")).expect("canonicalize .libra");
    let got = fs::canonicalize(String::from_utf8_lossy(&out.stdout).trim())
        .expect("canonicalize --git-dir");
    assert_eq!(got, expected);
}

#[test]
fn rev_parse_issue1054_toplevel() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--show-toplevel"], repo.path());
    assert_cli_success(&out, "rev-parse --show-toplevel");
    let expected = fs::canonicalize(repo.path()).expect("canonicalize repo");
    let got = fs::canonicalize(String::from_utf8_lossy(&out.stdout).trim())
        .expect("canonicalize --show-toplevel");
    assert_eq!(got, expected);
}

#[test]
fn rev_parse_issue1054_inside_worktree() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--is-inside-work-tree"], repo.path());
    assert_cli_success(&out, "rev-parse --is-inside-work-tree");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true\n");
}

#[test]
fn rev_parse_issue1054_verify_empty() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--verify"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "bare --verify must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "bare --verify must produce empty stdout"
    );

    let json_out = run_libra_command(&["--json", "rev-parse", "--verify"], repo.path());
    assert_eq!(json_out.status.code(), Some(128));
    assert!(json_out.stdout.is_empty());
    let report: serde_json::Value =
        serde_json::from_slice(&json_out.stderr).expect("JSON error envelope on stderr");
    assert_eq!(report["ok"], false);
    assert_eq!(report["error_code"], "LBR-CLI-003");
}

#[test]
fn rev_parse_issue1054_short_empty() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--short"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "bare --short must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "bare --short must produce empty stdout"
    );

    let json_out = run_libra_command(&["--json", "rev-parse", "--short"], repo.path());
    assert_eq!(json_out.status.code(), Some(128));
    assert!(json_out.stdout.is_empty());
    let report: serde_json::Value =
        serde_json::from_slice(&json_out.stderr).expect("JSON error envelope on stderr");
    assert_eq!(report["ok"], false);
    assert_eq!(report["error_code"], "LBR-CLI-003");
}

#[test]
fn rev_parse_issue1054_default_head() {
    let repo = create_committed_repo_via_cli();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let def = run_libra_command(&["rev-parse", "--default", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    assert_cli_success(&def, "rev-parse --default HEAD");
    assert_eq!(def.stdout, head.stdout);
}

#[test]
fn rev_parse_issue1054_dashdash() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--", "path"], repo.path());
    assert_cli_success(&out, "rev-parse -- path");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "--\npath\n");
}

#[test]
fn rev_parse_issue1054_json_empty() {
    let repo = create_committed_repo_via_cli();
    let json_out = run_libra_command(&["--json", "rev-parse"], repo.path());
    assert_cli_success(&json_out, "--json rev-parse");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["data"], serde_json::json!([]));

    let machine_out = run_libra_command(&["--machine", "rev-parse"], repo.path());
    assert_cli_success(&machine_out, "--machine rev-parse");
    let machine_str = String::from_utf8_lossy(&machine_out.stdout);
    let lines: Vec<&str> = machine_str.lines().collect();
    assert_eq!(lines.len(), 1, "--machine rev-parse must emit one line");
    let parsed: serde_json::Value =
        serde_json::from_str(lines[0]).expect("--machine output must be valid JSON");
    assert_eq!(parsed["data"], serde_json::json!([]));
}

#[test]
fn rev_parse_issue1054_abbrev_ref_empty() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--abbrev-ref"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

#[test]
fn rev_parse_issue1054_symbolic_empty() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--symbolic"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

#[test]
fn rev_parse_issue1054_sq_empty() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--sq"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

#[test]
fn rev_parse_issue1054_symbolic_full_name_empty() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-parse", "--symbolic-full-name"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
}

// ---------------------------------------------------------------------------
// RP-01 (issues/539.md + #839): single-revision mode resolves unwritten full
// object IDs and abbreviates via `ClientStorage::search_checked`
// ---------------------------------------------------------------------------

const RP01_U: &str = "4e7f78bd9739219f24b0205c82e90a7cc9271530";
const RP01_X: &str = "4e7f7f59ceb6e4cd995c984bd7eaa0a33ae8299f";
const RP01_U256: &str = "176f3ee60a7b798cce6f604d066d817a69cdf0c6080afa511366bc2b97e3eb5e";

fn rp01_f1_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create F1 repo");
    init_repo_via_cli(repo.path());
    let check = run_libra_command(&["cat-file", "-e", RP01_U], repo.path());
    assert_eq!(
        check.status.code(),
        Some(1),
        "F1 precondition: U must be absent from object database"
    );
    repo
}

fn rp01_f2_repo() -> tempfile::TempDir {
    let repo = rp01_f1_repo();
    let hashed =
        run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], repo.path(), "c968856\n");
    assert_cli_success(&hashed, "F2 write collision peer X");
    assert_eq!(
        String::from_utf8_lossy(&hashed.stdout),
        format!("{RP01_X}\n"),
        "F2 precondition: hash-object must produce X"
    );
    let check = run_libra_command(&["cat-file", "-e", RP01_U], repo.path());
    assert_eq!(
        check.status.code(),
        Some(1),
        "F2 precondition: U must remain absent from object database"
    );
    repo
}

fn rp01_f3_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create F3 sha256 repo");
    init_repo_via_cli_with_format(repo.path(), "sha256");
    let check = run_libra_command(&["cat-file", "-e", RP01_U256], repo.path());
    assert_eq!(
        check.status.code(),
        Some(1),
        "F3 precondition: U256 must be absent from object database"
    );
    repo
}

#[cfg(unix)]
struct ShardPermGuard {
    path: std::path::PathBuf,
    original_mode: u32,
}

#[cfg(unix)]
impl Drop for ShardPermGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            &self.path,
            std::fs::Permissions::from_mode(self.original_mode),
        );
    }
}

#[cfg(unix)]
fn rp01_f4_unreadable_shard() -> Option<(tempfile::TempDir, ShardPermGuard)> {
    use std::os::unix::fs::PermissionsExt;

    let repo = rp01_f2_repo();
    let shard = repo.path().join(".libra").join("objects").join("4e");
    let original_mode = std::fs::metadata(&shard)
        .expect("stat shard dir")
        .permissions()
        .mode();
    std::fs::set_permissions(&shard, std::fs::Permissions::from_mode(0o000))
        .expect("chmod shard dir 0o000");
    let guard = ShardPermGuard {
        path: shard.clone(),
        original_mode,
    };
    match std::fs::read_dir(&shard) {
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Some((repo, guard)),
        Ok(_) => {
            eprintln!("skipped (directory mode bits do not constrain root)");
            None
        }
        Err(err) => panic!(
            "unexpected error reading unreadable shard {}: {err}",
            shard.display()
        ),
    }
}

#[test]
fn rp01_short_unwritten() {
    let repo = rp01_f1_repo();
    let out = run_libra_command(&["rev-parse", "--short", RP01_U], repo.path());
    assert_cli_success(&out, "rev-parse --short U");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4e7f78b\n");
}

#[test]
fn rp01_short_len_unwritten() {
    let repo = rp01_f1_repo();
    let out = run_libra_command(&["rev-parse", "--short=12", RP01_U], repo.path());
    assert_cli_success(&out, "rev-parse --short=12 U");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4e7f78bd9739\n");
}

#[test]
fn rp01_verify_unwritten() {
    let repo = rp01_f1_repo();
    let out = run_libra_command(&["rev-parse", "--verify", RP01_U], repo.path());
    assert_cli_success(&out, "rev-parse --verify U");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{RP01_U}\n"));
}

#[test]
fn rp01_verify_uppercase() {
    let repo = rp01_f1_repo();
    let upper = RP01_U.to_ascii_uppercase();
    let out = run_libra_command(&["rev-parse", "--verify", &upper], repo.path());
    assert_cli_success(&out, "rev-parse --verify UPPER");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{RP01_U}\n"));
}

#[test]
fn rp01_verify_null_oid() {
    let repo = rp01_f1_repo();
    let zero = "0000000000000000000000000000000000000000";
    let out = run_libra_command(&["rev-parse", "--verify", zero], repo.path());
    assert_cli_success(&out, "rev-parse --verify zero oid");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{zero}\n"));
}

#[test]
fn rp01_default_verify_unwritten() {
    let repo = rp01_f1_repo();
    let out = run_libra_command(&["rev-parse", "--default", RP01_U, "--verify"], repo.path());
    assert_cli_success(&out, "rev-parse --default U --verify");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{RP01_U}\n"));
}

#[test]
fn rp01_quiet_verify_unwritten_exit() {
    let repo = rp01_f1_repo();
    let out = run_libra_command(&["--quiet", "rev-parse", "--verify", RP01_U], repo.path());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn rp01_json_short_unwritten() {
    let repo = rp01_f1_repo();
    let out = run_libra_command(&["--json", "rev-parse", "--short", RP01_U], repo.path());
    assert_cli_success(&out, "--json rev-parse --short U");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "mode": "short",
            "input": RP01_U,
            "value": "4e7f78b",
        })
    );
}

#[test]
fn rp01_short_collision_extends() {
    let repo = rp01_f2_repo();
    let out = run_libra_command(&["rev-parse", "--short=4", RP01_U], repo.path());
    assert_cli_success(&out, "rev-parse --short=4 U on F2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4e7f78\n");
}

#[test]
fn rp01_short_existing_peer_unchanged() {
    let repo = rp01_f2_repo();
    let out = run_libra_command(&["rev-parse", "--short=4", RP01_X], repo.path());
    assert_cli_success(&out, "rev-parse --short=4 X on F2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "4e7f\n");
}

#[test]
fn rp01_sha256_short_unwritten() {
    let repo = rp01_f3_repo();
    let out = run_libra_command(&["rev-parse", "--short", RP01_U256], repo.path());
    assert_cli_success(&out, "rev-parse --short U256");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "176f3ee\n");
}

#[test]
fn rp01_sha256_verify_unwritten() {
    let repo = rp01_f3_repo();
    let out = run_libra_command(&["rev-parse", "--verify", RP01_U256], repo.path());
    assert_cli_success(&out, "rev-parse --verify U256");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{RP01_U256}\n")
    );
}

#[test]
fn rp01_verify_peel_object_absent() {
    let repo = rp01_f1_repo();
    let spec = format!("{RP01_U}^{{object}}");
    let out = run_libra_command(&["rev-parse", "--verify", &spec], repo.path());
    assert!(!out.status.success(), "must fail for absent ^{{object}}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{spec}')")
    );
}

#[test]
fn rp01_verify_parent_absent() {
    let repo = rp01_f1_repo();
    let spec = format!("{RP01_U}^0");
    let out = run_libra_command(&["rev-parse", "--verify", &spec], repo.path());
    assert!(!out.status.success(), "must fail for absent ^0");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{spec}')")
    );
}

#[test]
fn rp01_verify_tree_path_absent() {
    let repo = rp01_f1_repo();
    let spec = format!("{RP01_U}:x");
    let out = run_libra_command(&["rev-parse", "--verify", &spec], repo.path());
    assert!(!out.status.success(), "must fail for absent :x");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{spec}')")
    );
}

#[test]
fn rp01_verify_abbrev_absent() {
    let repo = rp01_f1_repo();
    let spec = "4e7f78bd97";
    let out = run_libra_command(&["rev-parse", "--verify", spec], repo.path());
    assert!(!out.status.success(), "must fail for absent abbrev");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{spec}')")
    );
}

#[test]
fn rp01_verify_overlong_hex() {
    let repo = rp01_f1_repo();
    let spec = format!("{RP01_U}0");
    let out = run_libra_command(&["rev-parse", "--verify", &spec], repo.path());
    assert!(!out.status.success(), "must fail for 41-char hex");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{spec}')")
    );
}

#[test]
fn rp01_sha256_verify_sha1_length() {
    let repo = rp01_f3_repo();
    let out = run_libra_command(&["rev-parse", "--verify", RP01_U], repo.path());
    assert!(
        !out.status.success(),
        "must fail for 40-char hex in sha256 repo"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{RP01_U}')")
    );
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__msg() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(&["rev-parse", "--short=4", RP01_U], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        format!("fatal: Needed a single revision (could not resolve '{RP01_U}')")
    );
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__code() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(&["rev-parse", "--short=4", RP01_U], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().nth(1).unwrap_or(""),
        "Error-Code: LBR-CLI-003"
    );
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__exit() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(&["rev-parse", "--short=4", RP01_U], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__stdout() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(&["rev-parse", "--short=4", RP01_U], repo.path());
    assert!(out.stdout.is_empty(), "expected 0-byte stdout");
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__json() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(&["--json", "rev-parse", "--short=4", RP01_U], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let actual: serde_json::Value = serde_json::from_str(&stderr).expect("parse --json stderr");
    let expected = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 128,
        "severity": "fatal",
        "message": format!("Needed a single revision (could not resolve '{RP01_U}')"),
    });
    assert_eq!(actual, expected);
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__machine_exit() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(
        &["--machine", "rev-parse", "--short=4", RP01_U],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(1));
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__machine_stdout() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(
        &["--machine", "rev-parse", "--short=4", RP01_U],
        repo.path(),
    );
    assert!(out.stdout.is_empty(), "expected 0-byte stdout");
}

#[cfg(unix)]
#[test]
#[allow(non_snake_case)]
fn rp01_short_unreadable_shard__machine_stderr() {
    let Some((repo, _guard)) = rp01_f4_unreadable_shard() else {
        return;
    };
    let out = run_libra_command(
        &["--machine", "rev-parse", "--short=4", RP01_U],
        repo.path(),
    );
    assert!(out.stderr.is_empty(), "expected 0-byte stderr");
}

// ---------------------------------------------------------------------------
// BR-06 (plan-20261117-branch.md / #684): @{upstream} and <branch>@{upstream}
// ---------------------------------------------------------------------------

#[test]
fn upstream_revision() {
    // Fixture FU: F0 repo with c1, c2 on main; branch `up` at c1, `two` at c2;
    // `main` tracks local branch `up`.
    let repo = tempdir().expect("create FU repo");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "config user.email",
    );

    std::fs::write(p.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "up"], p), "create up");

    std::fs::write(p.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    assert_cli_success(&run_libra_command(&["branch", "two"], p), "create two");

    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "."], p),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/up"], p),
        "set branch.main.merge",
    );

    // AC1: on `main`, `rev-parse @{upstream}` prints `up`'s commit (c1).
    let ac1 = run_libra_command(&["rev-parse", "@{upstream}"], p);
    assert_cli_success(&ac1, "AC1 rev-parse @{upstream}");
    assert_eq!(String::from_utf8_lossy(&ac1.stdout).trim_end(), c1);

    // AC2: on `two`, `rev-parse main@{upstream}` prints `up`'s commit (c1).
    assert_cli_success(&run_libra_command(&["switch", "two"], p), "switch two");
    let ac2 = run_libra_command(&["rev-parse", "main@{upstream}"], p);
    assert_cli_success(&ac2, "AC2 rev-parse main@{upstream}");
    assert_eq!(String::from_utf8_lossy(&ac2.stdout).trim_end(), c1);

    // AC5 & AC6: fresh repo with `main` having no upstream configured exits 128
    // and reports `no upstream configured for branch 'main'`.
    let no_up = create_committed_repo_via_cli();
    let ac56 = run_libra_command(&["rev-parse", "@{upstream}"], no_up.path());
    assert_eq!(
        ac56.status.code(),
        Some(128),
        "AC5 expected exit 128, stderr={}",
        String::from_utf8_lossy(&ac56.stderr)
    );
    let stderr = String::from_utf8_lossy(&ac56.stderr);
    assert!(
        stderr.contains("no upstream configured for branch 'main'"),
        "AC6 expected upstream diagnostic, got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// BR-32 (plan-20261117-branch.md / #684): @{u}, @{UPSTREAM}, @{U} variants
// ---------------------------------------------------------------------------

fn br_upstream_fixture_fu() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("create FU repo");
    let p = repo.path();
    init_repo_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "config user.email",
    );

    std::fs::write(p.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "up"], p), "create up");

    std::fs::write(p.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "two"], p), "create two");

    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "."], p),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/up"], p),
        "set branch.main.merge",
    );

    (repo, c1, c2)
}

#[test]
fn upstream_short_and_case_variants() {
    let (repo, c1, _c2) = br_upstream_fixture_fu();
    let p = repo.path();

    // AC1: on `main`, `rev-parse @{u}` outputs `up`'s commit (c1).
    let ac1 = run_libra_command(&["rev-parse", "@{u}"], p);
    assert_cli_success(&ac1, "AC1 rev-parse @{u}");
    assert_eq!(String::from_utf8_lossy(&ac1.stdout).trim_end(), c1);

    // AC3: `rev-parse @{UPSTREAM}` outputs `up`'s commit (c1).
    let ac3 = run_libra_command(&["rev-parse", "@{UPSTREAM}"], p);
    assert_cli_success(&ac3, "AC3 rev-parse @{UPSTREAM}");
    assert_eq!(String::from_utf8_lossy(&ac3.stdout).trim_end(), c1);

    // AC4: `rev-parse @{U}` outputs `up`'s commit (c1).
    let ac4 = run_libra_command(&["rev-parse", "@{U}"], p);
    assert_cli_success(&ac4, "AC4 rev-parse @{U}");
    assert_eq!(String::from_utf8_lossy(&ac4.stdout).trim_end(), c1);

    // AC2: on `two`, `rev-parse main@{u}` outputs `up`'s commit (c1).
    assert_cli_success(&run_libra_command(&["switch", "two"], p), "switch two");
    let ac2 = run_libra_command(&["rev-parse", "main@{u}"], p);
    assert_cli_success(&ac2, "AC2 rev-parse main@{u}");
    assert_eq!(String::from_utf8_lossy(&ac2.stdout).trim_end(), c1);
}

// ---------------------------------------------------------------------------
// BR-31 (plan-20261117-branch.md / #684): @{upstream} / @{u} detached HEAD
// ---------------------------------------------------------------------------

#[test]
fn upstream_detached_head() {
    let (repo, c1, _c2) = br_upstream_fixture_fu();
    let p = repo.path();

    // Enter detached HEAD and verify precondition.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "main"], p),
        "detach HEAD",
    );
    let head_abbrev = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], p);
    assert_cli_success(&head_abbrev, "rev-parse --abbrev-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&head_abbrev.stdout).trim_end(),
        "HEAD"
    );

    // AC1: implicit `@{upstream}` on detached HEAD fails closed.
    let ac1 = run_libra_command(&["rev-parse", "@{upstream}"], p);
    assert!(
        !ac1.status.success(),
        "AC1 expected non-zero exit on detached HEAD"
    );
    let ac1_err = String::from_utf8_lossy(&ac1.stderr);
    assert!(
        ac1_err.contains("HEAD does not point to a branch"),
        "AC1 stderr={ac1_err}"
    );

    // AC2: implicit `@{u}` on detached HEAD fails closed.
    let ac2 = run_libra_command(&["rev-parse", "@{u}"], p);
    assert!(
        !ac2.status.success(),
        "AC2 expected non-zero exit on detached HEAD"
    );
    let ac2_err = String::from_utf8_lossy(&ac2.stderr);
    assert!(
        ac2_err.contains("HEAD does not point to a branch"),
        "AC2 stderr={ac2_err}"
    );

    // AC3: explicit `main@{upstream}` still resolves `up`'s commit (c1).
    let ac3 = run_libra_command(&["rev-parse", "main@{upstream}"], p);
    assert_cli_success(&ac3, "AC3 rev-parse main@{upstream}");
    assert_eq!(String::from_utf8_lossy(&ac3.stdout).trim_end(), c1);

    // AC4: explicit `main@{u}` still resolves `up`'s commit (c1).
    let ac4 = run_libra_command(&["rev-parse", "main@{u}"], p);
    assert_cli_success(&ac4, "AC4 rev-parse main@{u}");
    assert_eq!(String::from_utf8_lossy(&ac4.stdout).trim_end(), c1);
}

// ---------------------------------------------------------------------------
// BR-07 (plan-20261117-branch.md / #685): @{-N} & @{-1}@{upstream} revisions
// ---------------------------------------------------------------------------

#[test]
fn previous_branch_nth_revision() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("c2.txt"), "c2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c2.txt"], p), "add c2");
    assert_cli_success(&run_libra_command(&["commit", "-m", "c2"], p), "commit c2");
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "base", &c1], p),
        "branch base c1",
    );

    // Checkout history: main -> third -> other -> main (3 switch movements total).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "third", &c1], p),
        "switch -c third c1",
    );
    fs::write(p.join("t1.txt"), "t1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t1.txt"], p), "add t1");
    assert_cli_success(&run_libra_command(&["commit", "-m", "t1"], p), "commit t1");
    let t1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other", &c1], p),
        "switch -c other c1",
    );
    fs::write(p.join("o0.txt"), "o0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "o0.txt"], p), "add o0");
    assert_cli_success(&run_libra_command(&["commit", "-m", "o0"], p), "commit o0");
    let o0 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("o1.txt"), "o1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "o1.txt"], p), "add o1");
    assert_cli_success(&run_libra_command(&["commit", "-m", "o1"], p), "commit o1");
    let o1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "--set-upstream-to", "base", "other"], p),
        "set upstream of other to base",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    let distinct: std::collections::HashSet<&str> = [&c1, &c2, &t1, &o0, &o1]
        .into_iter()
        .map(String::as_str)
        .collect();
    assert_eq!(distinct.len(), 5, "all five commits must be distinct");

    // AC1: rev-parse @{-1} -> o1
    let ac1 = run_libra_command(&["rev-parse", "@{-1}"], p);
    assert_cli_success(&ac1, "AC1 rev-parse @{-1}");
    assert_eq!(String::from_utf8_lossy(&ac1.stdout).trim_end(), o1);

    // AC2: rev-parse @{-2} -> t1
    let ac2 = run_libra_command(&["rev-parse", "@{-2}"], p);
    assert_cli_success(&ac2, "AC2 rev-parse @{-2}");
    assert_eq!(String::from_utf8_lossy(&ac2.stdout).trim_end(), t1);

    // AC3: rev-parse @{-1}@{upstream} -> c1 (other's upstream base)
    let ac3 = run_libra_command(&["rev-parse", "@{-1}@{upstream}"], p);
    assert_cli_success(&ac3, "AC3 rev-parse @{-1}@{upstream}");
    assert_eq!(String::from_utf8_lossy(&ac3.stdout).trim_end(), c1);

    // AC4: rev-parse @{-1}~1 -> o0
    let ac4 = run_libra_command(&["rev-parse", "@{-1}~1"], p);
    assert_cli_success(&ac4, "AC4 rev-parse @{-1}~1");
    assert_eq!(String::from_utf8_lossy(&ac4.stdout).trim_end(), o0);

    // AC7: fewer than 5 checkouts -> rev-parse @{-5} exits 128
    let ac7 = run_libra_command(&["rev-parse", "@{-5}"], p);
    assert_eq!(
        ac7.status.code(),
        Some(128),
        "AC7 expected exit 128, got {:?}, stderr={}",
        ac7.status.code(),
        String::from_utf8_lossy(&ac7.stderr)
    );

    // AC8: rev-parse @{-0} exits 128
    let ac8 = run_libra_command(&["rev-parse", "@{-0}"], p);
    assert_eq!(
        ac8.status.code(),
        Some(128),
        "AC8 expected exit 128, got {:?}, stderr={}",
        ac8.status.code(),
        String::from_utf8_lossy(&ac8.stderr)
    );
}

#[test]
fn cf03_rev_parse_relative_tree_path() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("first.t"), "first\n").expect("write first.t");
    fs::create_dir_all(root.join("sub")).expect("create sub");
    fs::write(root.join("sub/x"), "x\n").expect("write sub/x");
    assert_cli_success(
        &run_libra_command(&["add", "first.t", "sub/x"], root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "relative", "--no-verify"], root),
        "commit",
    );

    let expected = run_libra_command(&["rev-parse", "HEAD:first.t"], root);
    assert_cli_success(&expected, "rev-parse HEAD:first.t");
    let actual = run_libra_command(&["rev-parse", "HEAD:../first.t"], &root.join("sub"));
    assert_cli_success(&actual, "rev-parse HEAD:../first.t in sub");
    assert_eq!(actual.stdout, expected.stdout);
}

/// Build fixture FP for BR-40 (`@{push}` transitional fail-closed guards):
/// local repo + remote `origin` (`main`, `topic`, `feature`, `published`) +
/// remote `other` (`main`), fetched into remote-tracking refs, with local
/// `main` tracking `origin/main`.
fn br_push_fixture_fp() -> (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir) {
    let origin = tempdir().expect("origin tempdir");
    init_repo_via_cli(origin.path());
    configure_identity_via_cli(origin.path());
    fs::write(origin.path().join("f.txt"), "origin-main\n").expect("write origin main");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], origin.path()),
        "origin add",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "origin main", "--no-verify"],
            origin.path(),
        ),
        "origin commit main",
    );
    for (branch, content) in [
        ("topic", "origin-topic\n"),
        ("feature", "origin-feature\n"),
        ("published", "origin-published\n"),
    ] {
        assert_cli_success(
            &run_libra_command(&["switch", "-c", branch, "main"], origin.path()),
            &format!("origin create {branch}"),
        );
        fs::write(origin.path().join("f.txt"), content).expect("write branch file");
        assert_cli_success(
            &run_libra_command(&["add", "f.txt"], origin.path()),
            "origin branch add",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", &format!("origin {branch}"), "--no-verify"],
                origin.path(),
            ),
            &format!("origin commit {branch}"),
        );
    }
    assert_cli_success(
        &run_libra_command(&["switch", "main"], origin.path()),
        "origin switch main",
    );

    let other = tempdir().expect("other tempdir");
    init_repo_via_cli(other.path());
    configure_identity_via_cli(other.path());
    fs::write(other.path().join("o.txt"), "other-main\n").expect("write other main");
    assert_cli_success(
        &run_libra_command(&["add", "o.txt"], other.path()),
        "other add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "other main", "--no-verify"], other.path()),
        "other commit main",
    );

    let local = tempdir().expect("local tempdir");
    init_repo_via_cli(local.path());
    configure_identity_via_cli(local.path());
    fs::write(local.path().join("local.txt"), "local-main\n").expect("write local main");
    assert_cli_success(
        &run_libra_command(&["add", "local.txt"], local.path()),
        "local add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local main", "--no-verify"], local.path()),
        "local commit main",
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                origin.path().to_str().expect("origin utf8"),
            ],
            local.path(),
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "other",
                other.path().to_str().expect("other utf8"),
            ],
            local.path(),
        ),
        "remote add other",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], local.path()),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "other"], local.path()),
        "fetch other",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], local.path()),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "branch.main.merge", "refs/heads/main"],
            local.path(),
        ),
        "set branch.main.merge",
    );

    (local, origin, other)
}

/// BR-40 (plan-20261117-branch.md / #684): all 8 transitional fail-closed
/// guards have been lifted by BR-25 (`upstream`), BR-26 (`remote.<r>.push`,
/// `remote.<r>.mirror`, `nothing`, `matching`, `current`), and BR-27
/// (`simple` / unset `push.default`). Verify malformed `push.default` still
/// fails closed.
#[test]
fn push_transition_fail_closed_guards() {
    let (local, _origin, _other) = br_push_fixture_fp();
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "bogus"], local.path()),
        "set push.default=bogus",
    );
    let out = run_libra_command(&["rev-parse", "@{push}"], local.path());
    assert!(
        !out.status.success(),
        "expected non-zero exit for malformed push.default=bogus, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("malformed value for push.default: bogus"),
        "expected malformed push.default error, got:\n{stderr}"
    );
}

fn br_rev_parse_stdout(repo: &Path, spec: &str, label: &str) -> String {
    let out = run_libra_command(&["rev-parse", spec], repo);
    assert_cli_success(&out, label);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// BR-25 (plan-20261117-branch.md / #684 4/9) with BR-26 refspec expectations:
/// covers remote selection precedence (`branch.<name>.pushRemote` >
/// `remote.pushDefault` > `branch.<name>.remote` > unique remote > `origin`)
/// and `push.default=upstream` (AC1–AC7) in fresh per-AC fixtures.
#[test]
fn push_remote_and_upstream() {
    // AC1: `push.default=upstream` resolves `@{push}` to `refs/remotes/origin/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC1 set push.default=upstream",
        );
        let expected = br_rev_parse_stdout(local.path(), "refs/remotes/origin/main", "AC1 origin");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC1 @{push}");
        assert_eq!(
            actual, expected,
            "AC1: upstream mode must return origin/main"
        );
    }

    // AC2: `push.default=upstream` + `branch.main.pushRemote=other` (no custom
    // `remote.other.push`) still returns `refs/remotes/origin/main` (Git
    // `remote.c:2003-2004` does not require pushRemote == upstream remote).
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC2 set push.default=upstream",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.pushRemote", "other"], local.path()),
            "AC2 set branch.main.pushRemote=other",
        );
        let expected = br_rev_parse_stdout(local.path(), "refs/remotes/origin/main", "AC2 origin");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC2 @{push}");
        assert_eq!(
            actual, expected,
            "AC2: upstream mode ignores differing pushRemote when remote.<r>.push is unset"
        );
    }

    // AC3: `pushRemote=other` beats `remote.pushDefault=origin` -> selects
    // `other`, whose `remote.other.push` maps to `refs/remotes/other/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC3 set push.default=upstream",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.other.push",
                    "refs/heads/main:refs/heads/main",
                ],
                local.path(),
            ),
            "AC3 set remote.other.push",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.pushRemote", "other"], local.path()),
            "AC3 set branch.main.pushRemote=other",
        );
        assert_cli_success(
            &run_libra_command(&["config", "remote.pushDefault", "origin"], local.path()),
            "AC3 set remote.pushDefault=origin",
        );
        let origin_oid =
            br_rev_parse_stdout(local.path(), "refs/remotes/origin/main", "AC3 origin");
        let other_oid = br_rev_parse_stdout(local.path(), "refs/remotes/other/main", "AC3 other");
        assert_ne!(
            origin_oid, other_oid,
            "fixture remotes must have distinct commits"
        );
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC3 @{push}");
        assert_eq!(
            actual, other_oid,
            "AC3: branch.main.pushRemote must take precedence over remote.pushDefault"
        );
    }

    // AC4: `pushRemote=origin` beats `remote.pushDefault=other` -> selects
    // `origin` (which has no `remote.origin.push`) -> `push.default=upstream`
    // returns `refs/remotes/origin/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC4 set push.default=upstream",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.other.push",
                    "refs/heads/main:refs/heads/main",
                ],
                local.path(),
            ),
            "AC4 set remote.other.push",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "branch.main.pushRemote", "origin"],
                local.path(),
            ),
            "AC4 set branch.main.pushRemote=origin",
        );
        assert_cli_success(
            &run_libra_command(&["config", "remote.pushDefault", "other"], local.path()),
            "AC4 set remote.pushDefault=other",
        );
        let expected = br_rev_parse_stdout(local.path(), "refs/remotes/origin/main", "AC4 origin");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC4 @{push}");
        assert_eq!(
            actual, expected,
            "AC4: branch.main.pushRemote=origin must beat remote.pushDefault=other"
        );
    }

    // AC5: `remote.pushDefault=other` beats `branch.main.remote=origin` ->
    // selects `other`, whose `remote.other.push` maps to `refs/remotes/other/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC5 set push.default=upstream",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.other.push",
                    "refs/heads/main:refs/heads/main",
                ],
                local.path(),
            ),
            "AC5 set remote.other.push",
        );
        assert_cli_success(
            &run_libra_command(&["config", "remote.pushDefault", "other"], local.path()),
            "AC5 set remote.pushDefault=other",
        );
        let other_oid = br_rev_parse_stdout(local.path(), "refs/remotes/other/main", "AC5 other");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC5 @{push}");
        assert_eq!(
            actual, other_oid,
            "AC5: remote.pushDefault must take precedence over branch.main.remote"
        );
    }

    // AC6: Unique remote fallback (only remote `other`, no `origin`, no
    // `branch.main.remote`) selects `other` (Git `remote.c:683-684`).
    {
        let other = tempdir().expect("AC6 other tempdir");
        init_repo_via_cli(other.path());
        configure_identity_via_cli(other.path());
        fs::write(other.path().join("o.txt"), "only-other-main\n").expect("write other");
        assert_cli_success(
            &run_libra_command(&["add", "o.txt"], other.path()),
            "AC6 add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "other", "--no-verify"], other.path()),
            "AC6 commit",
        );

        let local = tempdir().expect("AC6 local tempdir");
        init_repo_via_cli(local.path());
        configure_identity_via_cli(local.path());
        fs::write(local.path().join("l.txt"), "local-only\n").expect("write local");
        assert_cli_success(
            &run_libra_command(&["add", "l.txt"], local.path()),
            "AC6 l add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "local", "--no-verify"], local.path()),
            "AC6 l commit",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "remote",
                    "add",
                    "other",
                    other.path().to_str().expect("other utf8"),
                ],
                local.path(),
            ),
            "AC6 remote add other",
        );
        assert_cli_success(
            &run_libra_command(&["fetch", "other"], local.path()),
            "AC6 fetch other",
        );
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC6 set push.default=upstream",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.other.push",
                    "refs/heads/main:refs/heads/main",
                ],
                local.path(),
            ),
            "AC6 set remote.other.push",
        );
        let other_oid = br_rev_parse_stdout(local.path(), "refs/remotes/other/main", "AC6 other");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC6 @{push}");
        assert_eq!(
            actual, other_oid,
            "AC6: unique configured remote must be selected when branch.<name>.remote is unset"
        );
    }

    // AC7: Multiple remotes (`origin` + `other`) with no `branch.main.remote`
    // fall back to `origin` (Git `remote.c:685`).
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "branch.main.remote"], local.path()),
            "AC7 unset branch.main.remote",
        );
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "branch.main.merge"], local.path()),
            "AC7 unset branch.main.merge",
        );
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "upstream"], local.path()),
            "AC7 set push.default=upstream",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.origin.push",
                    "refs/heads/main:refs/heads/main",
                ],
                local.path(),
            ),
            "AC7 set remote.origin.push",
        );
        let origin_oid =
            br_rev_parse_stdout(local.path(), "refs/remotes/origin/main", "AC7 origin");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC7 @{push}");
        assert_eq!(
            actual, origin_oid,
            "AC7: multiple remotes with unset branch.<name>.remote must fall back to origin"
        );
    }
}

/// BR-26 (plan-20261117-branch.md / #684 8/9): covers `push.default=nothing`,
/// `current`, `matching`, custom `remote.<r>.push` refspecs (matching, wildcard,
/// negative, and non-matching), and `remote.<r>.mirror=true` (AC1–AC6).
#[test]
fn push_modes_and_refspec() {
    // AC1: `push.default=nothing` fails with exact Git diagnostic.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "nothing"], local.path()),
            "AC1 set push.default=nothing",
        );
        let out = run_libra_command(&["rev-parse", "@{push}"], local.path());
        assert!(!out.status.success(), "AC1 must exit non-zero");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("push has no destination (push.default is 'nothing')"),
            "AC1 unexpected stderr: {stderr}"
        );
    }

    // AC2: `push.default=current` on `feature` (tracking `origin/main`) maps to
    // `refs/remotes/origin/feature`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "feature"], local.path()),
            "AC2 switch -c feature",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.feature.remote", "origin"], local.path()),
            "AC2 branch.feature.remote",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "branch.feature.merge", "refs/heads/main"],
                local.path(),
            ),
            "AC2 branch.feature.merge",
        );
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "current"], local.path()),
            "AC2 set push.default=current",
        );
        let expected =
            br_rev_parse_stdout(local.path(), "refs/remotes/origin/feature", "AC2 feature");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC2 @{push}");
        assert_eq!(
            actual, expected,
            "AC2: push.default=current must resolve to same-named branch on push remote"
        );
    }

    // AC3: `push.default=matching` on `feature` (tracking `origin/main`) maps
    // identically to `current` (`refs/remotes/origin/feature`, Git `remote.c:1998-2001`).
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "feature"], local.path()),
            "AC3 switch -c feature",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.feature.remote", "origin"], local.path()),
            "AC3 branch.feature.remote",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "branch.feature.merge", "refs/heads/main"],
                local.path(),
            ),
            "AC3 branch.feature.merge",
        );
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "matching"], local.path()),
            "AC3 set push.default=matching",
        );
        let expected =
            br_rev_parse_stdout(local.path(), "refs/remotes/origin/feature", "AC3 feature");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC3 @{push}");
        assert_eq!(
            actual, expected,
            "AC3: push.default=matching must resolve to refs/remotes/origin/feature"
        );
    }

    // AC4: `remote.origin.push=refs/heads/main:refs/heads/published` maps `main`
    // to `refs/remotes/origin/published`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.origin.push",
                    "refs/heads/main:refs/heads/published",
                ],
                local.path(),
            ),
            "AC4 set remote.origin.push",
        );
        let expected = br_rev_parse_stdout(
            local.path(),
            "refs/remotes/origin/published",
            "AC4 published",
        );
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC4 @{push}");
        assert_eq!(
            actual, expected,
            "AC4: explicit remote.origin.push refspec must map main to origin/published"
        );
    }

    // AC5: `remote.origin.push=refs/heads/other:refs/heads/x` does not include
    // `main` and fails with exact Git diagnostic.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.origin.push",
                    "refs/heads/other:refs/heads/x",
                ],
                local.path(),
            ),
            "AC5 set remote.origin.push",
        );
        let out = run_libra_command(&["rev-parse", "@{push}"], local.path());
        assert!(!out.status.success(), "AC5 must exit non-zero");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("push refspecs for 'origin' do not include 'main'"),
            "AC5 unexpected stderr: {stderr}"
        );
    }

    // AC6: `remote.origin.mirror=true` with no upstream configured on `main`
    // resolves directly via `tracking_for_push_dest` to `refs/remotes/origin/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "branch.main.remote"], local.path()),
            "AC6 unset branch.main.remote",
        );
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "branch.main.merge"], local.path()),
            "AC6 unset branch.main.merge",
        );
        assert_cli_success(
            &run_libra_command(&["config", "remote.origin.mirror", "true"], local.path()),
            "AC6 set remote.origin.mirror=true",
        );
        let expected =
            br_rev_parse_stdout(local.path(), "refs/remotes/origin/main", "AC6 origin/main");
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "AC6 @{push}");
        assert_eq!(
            actual, expected,
            "AC6: mirror=true must map via tracking_for_push_dest without requiring upstream"
        );
    }

    // Extra coverage: wildcard + negative push refspec and missing local tracking branch.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(
                &["config", "remote.origin.push", "+refs/heads/*:refs/heads/*"],
                local.path(),
            ),
            "wildcard push refspec",
        );
        let expected = br_rev_parse_stdout(
            local.path(),
            "refs/remotes/origin/main",
            "wildcard origin/main",
        );
        let actual = br_rev_parse_stdout(local.path(), "@{push}", "wildcard @{push}");
        assert_eq!(actual, expected, "wildcard push refspec must match main");

        assert_cli_success(
            &run_libra_command(
                &["config", "--add", "remote.origin.push", "^refs/heads/main"],
                local.path(),
            ),
            "add negative push refspec",
        );
        let negated = run_libra_command(&["rev-parse", "@{push}"], local.path());
        assert!(
            !negated.status.success(),
            "negative refspec must exclude main"
        );
        assert!(
            String::from_utf8_lossy(&negated.stderr)
                .contains("push refspecs for 'origin' do not include 'main'"),
            "negative refspec unexpected stderr: {}",
            String::from_utf8_lossy(&negated.stderr)
        );
    }

    // Missing fetch tracking mapping fails closed with Git's tracking diagnostic.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "current"], local.path()),
            "set push.default=current",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/other:refs/remotes/origin/other",
                ],
                local.path(),
            ),
            "restrict remote.origin.fetch",
        );
        let out = run_libra_command(&["rev-parse", "@{push}"], local.path());
        assert!(!out.status.success(), "missing tracking branch must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "push destination 'refs/heads/main' on remote 'origin' has no local tracking branch"
            ),
            "missing tracking branch unexpected stderr: {stderr}"
        );
    }
}

/// BR-29 (plan-20261117-branch.md / #684 5/9): explicit `<branch>@{push}` and
/// case-insensitive `@{PUSH}` / `@{pUSh}` / `@{PuSH}` variants (AC1–AC4).
#[test]
fn push_explicit_branch_and_case() {
    let (local, _origin, _other) = br_push_fixture_fp();
    let lp = local.path();
    assert_cli_success(
        &run_libra_command(&["config", "push.default", "upstream"], lp),
        "set push.default=upstream",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], lp),
        "create local topic branch",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.topic.remote", "origin"], lp),
        "set branch.topic.remote=origin",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.topic.merge", "refs/heads/topic"], lp),
        "set branch.topic.merge=refs/heads/topic",
    );

    // AC1: `rev-parse topic@{push}` while on `main` resolves to `refs/remotes/origin/topic`.
    let expected_topic = br_rev_parse_stdout(lp, "refs/remotes/origin/topic", "origin/topic");
    let actual_topic = br_rev_parse_stdout(lp, "topic@{push}", "AC1 topic@{push}");
    assert_eq!(actual_topic, expected_topic, "AC1 topic@{{push}} mismatch");

    // AC2–AC4: case-insensitive `@{PUSH}`, `@{pUSh}`, `@{PuSH}` match `@{push}`.
    let baseline = br_rev_parse_stdout(lp, "@{push}", "baseline @{push}");
    assert_eq!(
        br_rev_parse_stdout(lp, "@{PUSH}", "AC2 @{PUSH}"),
        baseline,
        "AC2 @{{PUSH}} must match @{{push}}"
    );
    assert_eq!(
        br_rev_parse_stdout(lp, "@{pUSh}", "AC3 @{pUSh}"),
        baseline,
        "AC3 @{{pUSh}} must match @{{push}}"
    );
    assert_eq!(
        br_rev_parse_stdout(lp, "@{PuSH}", "AC4 @{PuSH}"),
        baseline,
        "AC4 @{{PuSH}} must match @{{push}}"
    );
}

/// BR-27 (plan-20261117-branch.md / #684 6/9): `@{push}` under default/unset
/// and explicit `push.default=simple` plus `tracking_for_push_dest` fetch
/// refspec mapping and diagnostic ordering (AC1–AC7).
#[test]
fn push_simple_and_tracking() {
    // AC1: unset `push.default` resolves `@{push}` on `main` to `refs/remotes/origin/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        let lp = local.path();
        let expected = br_rev_parse_stdout(lp, "refs/remotes/origin/main", "AC1 origin/main");
        let actual = br_rev_parse_stdout(lp, "@{push}", "AC1 @{push}");
        assert_eq!(
            actual, expected,
            "AC1 unset push.default must resolve to origin/main"
        );
    }

    // AC2: explicit `push.default=simple` resolves `@{push}` on `main` to `refs/remotes/origin/main`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["config", "push.default", "simple"], lp),
            "AC2 set push.default=simple",
        );
        let expected = br_rev_parse_stdout(lp, "refs/remotes/origin/main", "AC2 origin/main");
        let actual = br_rev_parse_stdout(lp, "@{push}", "AC2 @{push}");
        assert_eq!(
            actual, expected,
            "AC2 push.default=simple must resolve to origin/main"
        );
    }

    // AC3: `remote.origin.fetch=+refs/heads/*:refs/remotes/o2/*` maps push
    // destination through the fetch refspec (`refs/remotes/o2/main`), with
    // `refs/remotes/origin/main` absent.
    {
        let origin = create_committed_repo_via_cli();
        let op = origin.path();
        std::fs::write(op.join("origin-o2.txt"), "o2\n").expect("write origin-o2.txt");
        assert_cli_success(&run_libra_command(&["add", "origin-o2.txt"], op), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "origin o2 commit", "--no-verify"], op),
            "commit",
        );

        let local = create_committed_repo_via_cli();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["remote", "add", "origin", &op.to_string_lossy()], lp),
            "AC3 remote add origin",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/*:refs/remotes/o2/*",
                ],
                lp,
            ),
            "AC3 set custom remote.origin.fetch",
        );
        assert_cli_success(
            &run_libra_command(&["fetch", "origin"], lp),
            "AC3 fetch origin",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.remote", "origin"], lp),
            "AC3 branch.main.remote=origin",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.merge", "refs/heads/main"], lp),
            "AC3 branch.main.merge=refs/heads/main",
        );

        let missing_default =
            run_libra_command(&["rev-parse", "--verify", "refs/remotes/origin/main"], lp);
        assert!(
            !missing_default.status.success(),
            "AC3 precondition: refs/remotes/origin/main must not exist"
        );
        let expected = br_rev_parse_stdout(lp, "refs/remotes/o2/main", "AC3 refs/remotes/o2/main");
        let actual = br_rev_parse_stdout(lp, "@{push}", "AC3 @{push}");
        assert_eq!(
            actual, expected,
            "AC3 @{{push}} must resolve to refs/remotes/o2/main"
        );
    }

    // AC4: `main` without upstream fails with `no upstream configured for branch 'main'`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["branch", "--unset-upstream", "main"], lp),
            "AC4 unset upstream",
        );
        let out = run_libra_command(&["rev-parse", "@{push}"], lp);
        assert!(
            !out.status.success(),
            "AC4 expected failure without upstream"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("no upstream configured for branch 'main'"),
            "AC4 unexpected stderr: {stderr}"
        );
    }

    // AC5: `feature` tracks `origin/main` while `remote.origin.fetch` only maps
    // `refs/heads/main` -> `has no local tracking branch`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], lp),
            "AC5 create feature",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.feature.remote", "origin"], lp),
            "AC5 branch.feature.remote=origin",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.feature.merge", "refs/heads/main"], lp),
            "AC5 branch.feature.merge=refs/heads/main",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "remote.origin.fetch",
                    "+refs/heads/main:refs/remotes/origin/main",
                ],
                lp,
            ),
            "AC5 narrow remote.origin.fetch",
        );
        let out = run_libra_command(&["rev-parse", "feature@{push}"], lp);
        assert!(
            !out.status.success(),
            "AC5 expected failure when push dest has no local tracking branch"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "push destination 'refs/heads/feature' on remote 'origin' has no local tracking branch"
            ),
            "AC5 unexpected stderr: {stderr}"
        );
    }

    // AC6: `feature` tracks `origin/main` with default fetch refspec ->
    // `cannot resolve 'simple' push to a single destination`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["branch", "feature"], lp),
            "AC6 create feature",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.feature.remote", "origin"], lp),
            "AC6 branch.feature.remote=origin",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.feature.merge", "refs/heads/main"], lp),
            "AC6 branch.feature.merge=refs/heads/main",
        );
        let out = run_libra_command(&["rev-parse", "feature@{push}"], lp);
        assert!(
            !out.status.success(),
            "AC6 expected simple mismatch failure for feature tracking origin/main"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cannot resolve 'simple' push to a single destination"),
            "AC6 unexpected stderr: {stderr}"
        );
    }

    // AC7: triangular `branch.main.pushRemote=other` with default `simple` ->
    // `cannot resolve 'simple' push to a single destination`.
    {
        let (local, _origin, _other) = br_push_fixture_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.pushRemote", "other"], lp),
            "AC7 set branch.main.pushRemote=other",
        );
        let out = run_libra_command(&["rev-parse", "@{push}"], lp);
        assert!(
            !out.status.success(),
            "AC7 expected simple triangular failure"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cannot resolve 'simple' push to a single destination"),
            "AC7 unexpected stderr: {stderr}"
        );
    }
}

/// BR-30 (plan-20261117-branch.md / #684 7/9): detached HEAD rules for `@{push}`
/// (implicit `@{push}` fails with `HEAD does not point to a branch`; explicit
/// `main@{push}` succeeds under default `simple` mode).
#[test]
fn push_detached_head() {
    let (local, _origin, _other) = br_push_fixture_fp();
    let lp = local.path();

    let head_oid = br_rev_parse_stdout(lp, "HEAD", "HEAD oid");
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &head_oid], lp),
        "switch --detach HEAD",
    );
    let abbrev = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], lp);
    assert_cli_success(&abbrev, "precondition rev-parse --abbrev-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "HEAD",
        "precondition: HEAD must be detached"
    );

    // AC1: implicit `@{push}` on detached HEAD fails with `HEAD does not point to a branch`.
    let implicit = run_libra_command(&["rev-parse", "@{push}"], lp);
    assert!(
        !implicit.status.success(),
        "AC1 implicit @{{push}} must fail on detached HEAD"
    );
    let stderr = String::from_utf8_lossy(&implicit.stderr);
    assert!(
        stderr.contains("HEAD does not point to a branch"),
        "AC1 unexpected stderr: {stderr}"
    );

    // AC2: explicit `main@{push}` on detached HEAD resolves to `refs/remotes/origin/main`
    // (with unset `push.default`).
    let expected = br_rev_parse_stdout(lp, "refs/remotes/origin/main", "AC2 origin/main");
    let actual = br_rev_parse_stdout(lp, "main@{push}", "AC2 main@{push}");
    assert_eq!(
        actual, expected,
        "AC2 main@{{push}} on detached HEAD must resolve to origin/main"
    );
}

// ---------------------------------------------------------------------------
// PLM-10 (#947): `rev-parse --show-ref-format` (dual-backend) and
// `--all`/`--exclude`/`--exclude-hidden`/`--branches`/`--tags`/`--remotes`/
// `--glob`/`--not` (TC-3457, TC-3458).
// ---------------------------------------------------------------------------

#[test]
fn plm10_show_ref_format_and_object_format_from_subdir_and_dash_c() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let sub = p.join("nested").join("dir");
    std::fs::create_dir_all(&sub).expect("mkdir nested/dir");

    let expected_ref_format = if cfg!(feature = "storage-redb") {
        "redb"
    } else {
        "sqlite"
    };

    for flag in ["--show-ref-format", "--show-ref-storage-format"] {
        // From repo root
        let root_out = run_libra_command(&["rev-parse", flag], p);
        assert_cli_success(&root_out, flag);
        assert_eq!(
            String::from_utf8_lossy(&root_out.stdout).trim(),
            expected_ref_format,
            "{flag} at repo root must report active backend"
        );

        // From nested subdir
        let sub_out = run_libra_command(&["rev-parse", flag], &sub);
        assert_cli_success(&sub_out, "subdir --show-ref-format");
        assert_eq!(
            String::from_utf8_lossy(&sub_out.stdout).trim(),
            expected_ref_format
        );

        // Via `-C <repo>` from outside the repo
        let outside = tempdir().expect("outside dir");
        let dash_c = run_libra_command(
            &["-C", p.to_str().unwrap(), "rev-parse", flag],
            outside.path(),
        );
        assert_cli_success(&dash_c, "-C rev-parse --show-ref-format");
        assert_eq!(
            String::from_utf8_lossy(&dash_c.stdout).trim(),
            expected_ref_format
        );

        // JSON mode
        let json_out = run_libra_command(&["--json", "rev-parse", flag], p);
        assert_cli_success(&json_out, "--json --show-ref-format");
        let parsed: serde_json::Value =
            serde_json::from_slice(&json_out.stdout).expect("valid JSON");
        assert_eq!(parsed["data"]["ref_storage_format"], expected_ref_format);
        assert_eq!(parsed["data"]["ref_format"], expected_ref_format);
    }

    // `--show-object-format` from subdir and via `-C`
    let obj_sub = run_libra_command(&["rev-parse", "--show-object-format"], &sub);
    assert_cli_success(&obj_sub, "subdir --show-object-format");
    assert_eq!(String::from_utf8_lossy(&obj_sub.stdout).trim(), "sha1");

    let outside = tempdir().expect("outside dir");
    let obj_c = run_libra_command(
        &[
            "-C",
            p.to_str().unwrap(),
            "rev-parse",
            "--show-object-format",
        ],
        outside.path(),
    );
    assert_cli_success(&obj_c, "-C --show-object-format");
    assert_eq!(String::from_utf8_lossy(&obj_c.stdout).trim(), "sha1");
}

#[test]
fn plm10_tc3457_tc3458_all_exclude_branches_tags_remotes_glob_and_not() {
    let origin = create_committed_repo_via_cli();
    let op = origin.path();
    std::fs::write(op.join("remote.txt"), "remote\n").expect("write remote.txt");
    assert_cli_success(&run_libra_command(&["add", "remote.txt"], op), "add remote");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "remote commit", "--no-verify"], op),
        "commit remote",
    );

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(&run_libra_command(&["branch", "feat"], p), "branch feat");
    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "tag v1");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", op.to_str().unwrap()], p),
        "remote add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], p), "fetch origin");
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/notes/commits", &head_oid], p),
        "update-ref refs/notes/commits",
    );

    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &format!("rev-parse {args:?}"));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // `--symbolic-full-name --all` lists all `refs/*` (and never `HEAD`).
    let all_refs = lines(&["rev-parse", "--symbolic-full-name", "--all"]);
    assert_eq!(
        all_refs,
        vec![
            "refs/heads/feat",
            "refs/heads/main",
            "refs/notes/commits",
            "refs/remotes/origin/main",
            "refs/tags/v1",
        ]
    );

    // TC-3457/TC-3458: `--exclude=refs/remotes/* --all` drops remote refs only.
    let no_remotes = lines(&[
        "rev-parse",
        "--symbolic-full-name",
        "--exclude=refs/remotes/*",
        "--all",
    ]);
    assert_eq!(
        no_remotes,
        vec![
            "refs/heads/feat",
            "refs/heads/main",
            "refs/notes/commits",
            "refs/tags/v1",
        ]
    );

    // Positional scoping: `--exclude` applies ONLY to the immediately following
    // `--all`, and resets before `--remotes`.
    let scoped = lines(&[
        "rev-parse",
        "--symbolic-full-name",
        "--exclude=refs/remotes/*",
        "--all",
        "--remotes",
    ]);
    assert_eq!(
        scoped,
        vec![
            "refs/heads/feat",
            "refs/heads/main",
            "refs/notes/commits",
            "refs/tags/v1",
            "refs/remotes/origin/main",
        ]
    );

    // `--exclude` matches short branch name under `--branches`.
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude=feat",
            "--branches",
        ]),
        vec!["refs/heads/main"]
    );
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--branches=m*"]),
        vec!["refs/heads/main"]
    );
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--tags"]),
        vec!["refs/tags/v1"]
    );
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--glob=heads/*"]),
        vec!["refs/heads/feat", "refs/heads/main"]
    );

    // `--not` toggles `^` prefix for subsequent entries.
    assert_eq!(
        lines(&[
            "rev-parse",
            "--not",
            "--symbolic-full-name",
            "--branches=m*"
        ]),
        vec!["^refs/heads/main"]
    );
    assert_eq!(
        lines(&["rev-parse", "--branches=m*", "--not", "HEAD"]),
        vec![head_oid.clone(), format!("^{head_oid}")]
    );

    // `--revs-only --exclude=refs/remotes/* --all` resolves all non-remote OIDs.
    let revs_only = lines(&[
        "rev-parse",
        "--revs-only",
        "--exclude=refs/remotes/*",
        "--all",
    ]);
    assert_eq!(revs_only.len(), 4);
    assert!(revs_only.iter().all(|oid| oid == &head_oid));

    // Detached HEAD still does not appear in `--all`.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &head_oid], p),
        "detach HEAD",
    );
    let detached_all = lines(&["rev-parse", "--symbolic-full-name", "--all"]);
    assert!(
        !detached_all.iter().any(|r| r == "HEAD"),
        "rev-parse --all must not include HEAD even when detached: {detached_all:?}"
    );
}

#[test]
fn plm10_exclude_hidden_sections_negation_and_validation() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "secret"], p),
        "branch secret",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/notes/commits", &head_oid], p),
        "update-ref refs/notes/commits",
    );

    // Configure cascaded transfer.hideRefs + section-specific hideRefs with negation.
    assert_cli_success(
        &run_libra_command(&["config", "--add", "transfer.hideRefs", "refs/notes"], p),
        "set transfer.hideRefs",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "--add", "fetch.hideRefs", "refs/heads/secret"],
            p,
        ),
        "set fetch.hideRefs",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--add",
                "uploadpack.hideRefs",
                "!refs/notes/commits",
            ],
            p,
        ),
        "set uploadpack.hideRefs negation",
    );

    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &format!("rev-parse {args:?}"));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // fetch hides both refs/notes (from transfer) and refs/heads/secret (from fetch).
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude-hidden=fetch",
            "--all",
        ]),
        vec!["refs/heads/main"]
    );

    // uploadpack inherits transfer.hideRefs=refs/notes, then unhides !refs/notes/commits.
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude-hidden=uploadpack",
            "--all",
        ]),
        vec!["refs/heads/main", "refs/heads/secret", "refs/notes/commits"]
    );

    // receive inherits transfer.hideRefs=refs/notes.
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude-hidden=receive",
            "--all",
        ]),
        vec!["refs/heads/main", "refs/heads/secret"]
    );

    // Invalid section fails with exit 128.
    let bad = run_libra_command(&["rev-parse", "--exclude-hidden=bogus", "--all"], p);
    assert_eq!(bad.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unsupported section for hidden refs: bogus")
    );

    // Duplicate pending `--exclude-hidden=` fails with exit 128.
    let dup = run_libra_command(
        &[
            "rev-parse",
            "--exclude-hidden=fetch",
            "--exclude-hidden=receive",
            "--all",
        ],
        p,
    );
    assert_eq!(dup.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&dup.stderr).contains("--exclude-hidden= passed more than once")
    );

    // `--exclude-hidden` before `--branches` fails with exit 129.
    let conflict = run_libra_command(&["rev-parse", "--exclude-hidden=fetch", "--branches"], p);
    assert_eq!(conflict.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&conflict.stderr)
            .contains("options '--exclude-hidden' and '--branches' cannot be used together")
    );
}

#[test]
fn plm10_symrefs_in_branches_tags_remotes_all_glob_and_exclude() {
    let origin = create_committed_repo_via_cli();
    let op = origin.path();
    std::fs::write(op.join("remote.txt"), "remote\n").expect("write remote.txt");
    assert_cli_success(&run_libra_command(&["add", "remote.txt"], op), "add remote");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "remote commit", "--no-verify"], op),
        "commit remote",
    );
    let remote_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], op).stdout)
        .trim()
        .to_string();

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "tag v1");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", op.to_str().unwrap()], p),
        "remote add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], p), "fetch origin");

    for (name, target) in [
        ("refs/heads/b", "refs/heads/main"),
        ("refs/heads/a", "refs/heads/b"),
        ("refs/heads/to-remote", "refs/remotes/origin/main"),
        ("refs/heads/dangling", "refs/heads/missing"),
        ("refs/heads/cyc1", "refs/heads/cyc2"),
        ("refs/heads/cyc2", "refs/heads/cyc1"),
        ("refs/tags/tlink", "refs/tags/v1"),
        ("refs/remotes/origin/rlink", "refs/remotes/origin/main"),
    ] {
        assert_cli_success(
            &run_libra_command(&["symbolic-ref", name, target], p),
            &format!("symbolic-ref {name} -> {target}"),
        );
    }

    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &format!("rev-parse {args:?}"));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // `--branches` includes chained and cross-namespace symrefs, omitting dangling/cyclic.
    assert_eq!(
        lines(&["rev-parse", "--branches"]),
        vec![
            main_oid.clone(),
            main_oid.clone(),
            main_oid.clone(),
            remote_oid.clone(),
        ]
    );
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--branches"]),
        vec![
            "refs/heads/a",
            "refs/heads/b",
            "refs/heads/main",
            "refs/heads/to-remote",
        ]
    );
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude=a",
            "--branches"
        ]),
        vec!["refs/heads/b", "refs/heads/main", "refs/heads/to-remote"]
    );

    // `--tags` and `--remotes` include their scoped symbolic refs.
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--tags"]),
        vec!["refs/tags/tlink", "refs/tags/v1"]
    );
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--remotes"]),
        vec!["refs/remotes/origin/main", "refs/remotes/origin/rlink"]
    );

    // `--all` and `--glob=refs/heads/*` include resolved symrefs and honor `--exclude=refs/heads/a`.
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--all"]),
        vec![
            "refs/heads/a",
            "refs/heads/b",
            "refs/heads/main",
            "refs/heads/to-remote",
            "refs/remotes/origin/main",
            "refs/remotes/origin/rlink",
            "refs/tags/tlink",
            "refs/tags/v1",
        ]
    );
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude=refs/heads/a",
            "--all",
        ]),
        vec![
            "refs/heads/b",
            "refs/heads/main",
            "refs/heads/to-remote",
            "refs/remotes/origin/main",
            "refs/remotes/origin/rlink",
            "refs/tags/tlink",
            "refs/tags/v1",
        ]
    );
    assert_eq!(
        lines(&["rev-parse", "--symbolic-full-name", "--glob=refs/heads/*"]),
        vec![
            "refs/heads/a",
            "refs/heads/b",
            "refs/heads/main",
            "refs/heads/to-remote",
        ]
    );
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude=refs/heads/a",
            "--glob=refs/heads/*",
        ]),
        vec!["refs/heads/b", "refs/heads/main", "refs/heads/to-remote"]
    );

    // `--exclude-hidden` filters symbolic refs just like direct refs.
    assert_cli_success(
        &run_libra_command(&["config", "--add", "fetch.hideRefs", "refs/heads/a"], p),
        "config fetch.hideRefs",
    );
    assert_eq!(
        lines(&[
            "rev-parse",
            "--symbolic-full-name",
            "--exclude-hidden=fetch",
            "--glob=refs/heads/*",
        ]),
        vec!["refs/heads/b", "refs/heads/main", "refs/heads/to-remote"]
    );
}

#[test]
fn plm04_short_repeatable_clamp_invalid_and_core_abbrev() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let full = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Repeatable `--short`: last wins.
    let rep = run_libra_command(&["rev-parse", "--short=5", "--short=10", "HEAD"], p);
    assert_cli_success(&rep, "repeatable --short=5 --short=10");
    assert_eq!(String::from_utf8_lossy(&rep.stdout).trim(), &full[..10]);

    // Clamping `<4` to 4 per Git `MINIMUM_ABBREV`.
    for tiny in ["--short=0", "--short=2", "--short=3"] {
        let out = run_libra_command(&["rev-parse", tiny, "HEAD"], p);
        assert_cli_success(&out, tiny);
        let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert!(
            got.len() >= 4 && full.starts_with(&got),
            "{tiny} must clamp to >=4, got {got:?}"
        );
        assert_eq!(got.len(), 4, "{tiny} expected len 4 in single-commit repo");
    }

    // Invalid `--short` values fail with exit 128 and specific diagnostic (not Needed a single revision).
    for bad in ["--short=abc", "--short=-1"] {
        let out = run_libra_command(&["rev-parse", bad, "HEAD"], p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{bad} must exit 128, got {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("invalid --short length"),
            "{bad} diagnostic must mention invalid --short length: {stderr}"
        );
    }

    // `core.abbrev` via `-c` and repo config when bare `--short` is passed.
    let cfg_12 = run_libra_command(&["-c", "core.abbrev=12", "rev-parse", "--short", "HEAD"], p);
    assert_cli_success(&cfg_12, "-c core.abbrev=12 --short");
    assert_eq!(String::from_utf8_lossy(&cfg_12.stdout).trim(), &full[..12]);

    // Explicit `--short=6` overrides `core.abbrev=12`, and trailing bare `--short` restores `core.abbrev=12`.
    let override_then_bare = run_libra_command(
        &[
            "-c",
            "core.abbrev=12",
            "rev-parse",
            "--short=6",
            "--short",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(
        &override_then_bare,
        "--short=6 --short under core.abbrev=12",
    );
    assert_eq!(
        String::from_utf8_lossy(&override_then_bare.stdout).trim(),
        &full[..12]
    );

    let cfg_no = run_libra_command(&["-c", "core.abbrev=no", "rev-parse", "--short", "HEAD"], p);
    assert_cli_success(&cfg_no, "-c core.abbrev=no --short");
    assert_eq!(String::from_utf8_lossy(&cfg_no.stdout).trim(), full);

    let cfg_auto = run_libra_command(
        &["-c", "core.abbrev=auto", "rev-parse", "--short", "HEAD"],
        p,
    );
    assert_cli_success(&cfg_auto, "-c core.abbrev=auto --short");
    assert_eq!(String::from_utf8_lossy(&cfg_auto.stdout).trim(), &full[..7]);

    // Invalid `core.abbrev` values fail closed with exit 128.
    for bad_cfg in ["core.abbrev=2", "core.abbrev=bogus"] {
        let out = run_libra_command(&["-c", bad_cfg, "rev-parse", "--short", "HEAD"], p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{bad_cfg} must exit 128, got {:?}",
            out.status.code()
        );
    }

    // Repo-local `core.abbrev=11` works on both SQLite and Redb.
    assert_cli_success(
        &run_libra_command(&["config", "core.abbrev", "11"], p),
        "config core.abbrev 11",
    );
    let local_11 = run_libra_command(&["rev-parse", "--short", "HEAD"], p);
    assert_cli_success(&local_11, "repo core.abbrev=11");
    assert_eq!(
        String::from_utf8_lossy(&local_11.stdout).trim(),
        &full[..11]
    );
}

#[test]
fn plm04_abbrev_ref_oid_and_tag_and_sq_trailing_space() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let full = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Create a tag so `--abbrev-ref` also tests tags.
    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "create tag v1");
    let tag_short = run_libra_command(&["rev-parse", "--abbrev-ref", "refs/tags/v1"], p);
    assert_cli_success(&tag_short, "--abbrev-ref refs/tags/v1");
    assert_eq!(String::from_utf8_lossy(&tag_short.stdout).trim(), "v1");

    // `--abbrev-ref <oid>` and `--abbrev-ref HEAD~0` succeed with empty stdout (matching Git).
    for non_sym in [full.as_str(), "HEAD~0", "HEAD^{commit}"] {
        let out = run_libra_command(&["rev-parse", "--abbrev-ref", non_sym], p);
        assert_cli_success(&out, non_sym);
        assert!(
            out.stdout.is_empty(),
            "--abbrev-ref {non_sym} must print nothing, got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // Unknown revision under `--abbrev-ref` exits 128.
    let bogus = run_libra_command(&["rev-parse", "--abbrev-ref", "no-such-ref"], p);
    assert_eq!(bogus.status.code(), Some(128));

    // `--sq` exact Git trailing-space and multi-arg quoting parity.
    let sq1 = run_libra_command(&["rev-parse", "--sq", "HEAD"], p);
    assert_cli_success(&sq1, "--sq HEAD");
    assert_eq!(String::from_utf8_lossy(&sq1.stdout), format!("'{full}' "));

    let sq2 = run_libra_command(&["rev-parse", "--sq", "HEAD", "--", "a b", "c'd"], p);
    assert_cli_success(&sq2, "--sq HEAD -- paths");
    assert_eq!(
        String::from_utf8_lossy(&sq2.stdout),
        format!("'{full}' '--' 'a b' 'c'\\''d' ")
    );
}

#[test]
fn plm04_tc3170_gitlink_null_sha1_rejected_and_colon_submodule_resolves() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let zero = "0".repeat(head.len());

    // TC-3170 part 1: `--cacheinfo` rejects gitlink null sha1 with exit 128.
    let null_gitlink = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{zero},sub"),
        ],
        p,
    );
    assert_eq!(
        null_gitlink.status.code(),
        Some(128),
        "null gitlink cacheinfo must exit 128: {}",
        String::from_utf8_lossy(&null_gitlink.stderr)
    );

    // TC-3170 part 2: valid non-null 160000 gitlink resolves via `rev-parse :sub`
    // even when the referenced commit does not exist in the superproject store.
    let synthetic_oid = "1234567890abcdef1234567890abcdef12345678";
    let add_gitlink = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{synthetic_oid},sub"),
        ],
        p,
    );
    assert_cli_success(&add_gitlink, "stage non-null 160000 gitlink");

    let rev = run_libra_command(&["rev-parse", ":sub"], p);
    assert_cli_success(&rev, "rev-parse :sub");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), synthetic_oid);
}

#[test]
fn plm04_corrupt_pack_index_propagates_through_rev_parse_short_prefix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let pack_dir = p.join(".libra/objects/pack");
    std::fs::create_dir_all(&pack_dir).unwrap();
    std::fs::write(
        pack_dir.join("pack-0000000000000000000000000000000000000000.pack"),
        b"PACK\x00\x00\x00\x02\x00\x00\x00\x00",
    )
    .unwrap();
    std::fs::write(
        pack_dir.join("pack-0000000000000000000000000000000000000000.idx"),
        b"corrupt",
    )
    .unwrap();

    // Short hex prefix invokes `resolve_hash_atom_typed` -> `ClientStorage::search_result`
    // -> `search_checked`, which must surface the corrupt pack index error rather than
    // swallowing it as an unknown revision.
    let out = run_libra_command(&["rev-parse", "abcdef0"], p);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001") || stderr.contains("LBR-REPO-002"),
        "corrupt pack-index error must propagate as IO/RepoCorrupt, got: {stderr}"
    );
}

#[test]
fn cfp13_rev_parse_show_ref_storage_format_reports_configured_extension() {
    let root = tempdir().expect("tempdir");
    let files_repo = root.path().join("files-repo");
    assert_cli_success(
        &run_libra_command(
            &[
                "init",
                "--ref-storage-format=files",
                files_repo.to_str().unwrap(),
            ],
            root.path(),
        ),
        "init --ref-storage-format=files",
    );

    for flag in ["--show-ref-storage-format", "--show-ref-format"] {
        let out = run_libra_command(&["rev-parse", flag], &files_repo);
        assert_cli_success(&out, flag);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "files");

        let json_out = run_libra_command(&["--json", "rev-parse", flag], &files_repo);
        assert_cli_success(&json_out, "--json rev-parse");
        let parsed: serde_json::Value =
            serde_json::from_slice(&json_out.stdout).expect("valid json");
        assert_eq!(parsed["data"]["ref_storage_format"], "files");
        assert_eq!(parsed["data"]["ref_format"], "files");
    }

    // Without `extensions.refstorage`, `--show-ref-storage-format` reports the
    // actual repository storage backend (`sqlite` or `redb`).
    let default_repo = root.path().join("default-repo");
    init_repo_via_cli(&default_repo);
    let expected_backend = if default_repo.join(".libra/libra.db").exists() {
        "sqlite"
    } else {
        "redb"
    };
    let default_out = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &default_repo);
    assert_cli_success(&default_out, "rev-parse --show-ref-storage-format default");
    assert_eq!(
        String::from_utf8_lossy(&default_out.stdout).trim(),
        expected_backend
    );
}

#[tokio::test]
#[serial(cwd)]
async fn cfp13_rev_parse_show_ref_storage_format_fails_closed_on_invalid_value_and_corrupt_db() {
    use clap::Parser;
    use libra::{
        command::rev_parse::{self, RevParseArgs},
        internal::config::ConfigKv,
        utils::{error::StableErrorCode, output::OutputConfig, test},
    };

    let root = tempdir().expect("tempdir");

    // (a) Invalid `extensions.refstorage` config value must fail closed with RepoCorrupt
    // instead of silently falling back to the backend default.
    let invalid_repo = root.path().join("invalid-refstorage");
    init_repo_via_cli(&invalid_repo);
    {
        let _guard = test::ChangeDirGuard::new(&invalid_repo);
        ConfigKv::set("extensions.refstorage", "bogus-format", false)
            .await
            .expect("seed invalid extensions.refstorage");

        let args = RevParseArgs::try_parse_from(["rev-parse", "--show-ref-storage-format"])
            .expect("parse args");
        let err = rev_parse::execute_safe(args, &OutputConfig::default())
            .await
            .expect_err("invalid extensions.refstorage must fail closed");
        assert_eq!(
            err.stable_code(),
            StableErrorCode::RepoCorrupt,
            "expected RepoCorrupt for invalid extensions.refstorage, got {err:?}"
        );
        assert!(
            err.message().contains("bogus-format"),
            "error should mention invalid value, got: {}",
            err.message()
        );
    }
    let invalid_cli = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &invalid_repo);
    assert!(
        !invalid_cli.status.success(),
        "CLI rev-parse --show-ref-storage-format must fail on invalid extensions.refstorage"
    );
    assert!(
        String::from_utf8_lossy(&invalid_cli.stdout)
            .trim()
            .is_empty(),
        "must not print fallback format on stdout, got: {}",
        String::from_utf8_lossy(&invalid_cli.stdout)
    );

    // (b) Corrupt local repository DB must fail closed instead of silently reporting
    // the default storage backend.
    let corrupt_repo = root.path().join("corrupt-db-repo");
    init_repo_via_cli(&corrupt_repo);
    let sqlite_db = corrupt_repo.join(".libra/libra.db");
    let redb_dir = corrupt_repo.join(".libra/redb");
    if sqlite_db.exists() {
        std::fs::write(&sqlite_db, b"not a valid sqlite database file").unwrap();
    } else if redb_dir.is_dir() {
        let mut corrupted_any = false;
        for entry in std::fs::read_dir(&redb_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "redb") {
                std::fs::write(&path, b"not a valid redb database file").unwrap();
                corrupted_any = true;
            }
        }
        assert!(corrupted_any, "expected at least one .redb file to corrupt");
    } else {
        panic!("unexpected repository layout without sqlite or redb db");
    }

    {
        let _guard = test::ChangeDirGuard::new(&corrupt_repo);
        let args = RevParseArgs::try_parse_from(["rev-parse", "--show-ref-storage-format"])
            .expect("parse args");
        let err = rev_parse::execute_safe(args, &OutputConfig::default())
            .await
            .expect_err("corrupt local repo DB must fail closed");
        assert!(
            matches!(
                err.stable_code(),
                StableErrorCode::IoReadFailed | StableErrorCode::RepoCorrupt
            ),
            "expected IoReadFailed or RepoCorrupt on corrupt DB, got {err:?}"
        );
    }

    let corrupt_cli = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &corrupt_repo);
    assert!(
        !corrupt_cli.status.success(),
        "CLI rev-parse --show-ref-storage-format must fail on corrupt local DB"
    );
    assert!(
        String::from_utf8_lossy(&corrupt_cli.stdout)
            .trim()
            .is_empty(),
        "must not print fallback backend on stdout when DB is corrupt, got: {}",
        String::from_utf8_lossy(&corrupt_cli.stdout)
    );
}

/// GIC-17 (#987 / TC-2569): explicit `--work-tree` / `GIT_WORK_TREE` overrides
/// `core.bare=true` and global `--bare` in `rev-parse` queries across both
/// SQLite and pure-Redb.
#[test]
fn gic17_rev_parse_explicit_work_tree_overrides_core_bare() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    std::fs::write(src.join("file.txt"), "hello\n").expect("write file");
    assert_cli_success(&run_libra_command(&["add", "file.txt"], &src), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &src),
        "commit initial",
    );

    let bare = root.path().join("bare.libra");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                src.to_str().expect("utf-8 src"),
                bare.to_str().expect("utf-8 bare"),
            ],
            root.path(),
        ),
        "clone --bare",
    );

    let wt = root.path().join("worktree");
    std::fs::create_dir_all(&wt).expect("mkdir worktree");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&outside).expect("mkdir outside");

    // 1. Without an explicit worktree, the bare repo reports bare=true,
    // inside-work-tree=false, and rejects `--show-toplevel`.
    let bare_is_bare = run_libra_command(&["rev-parse", "--is-bare-repository"], &bare);
    assert_cli_success(&bare_is_bare, "bare --is-bare-repository");
    assert_eq!(String::from_utf8_lossy(&bare_is_bare.stdout).trim(), "true");

    let bare_inside = run_libra_command(&["rev-parse", "--is-inside-work-tree"], &bare);
    assert_cli_success(&bare_inside, "bare --is-inside-work-tree");
    assert_eq!(String::from_utf8_lossy(&bare_inside.stdout).trim(), "false");

    let bare_toplevel = run_libra_command_with_env(
        &["rev-parse", "--show-toplevel"],
        &outside,
        &[("GIT_DIR", bare.to_str().expect("utf-8 bare"))],
    );
    assert!(!bare_toplevel.status.success());
    let (stderr, report) = parse_cli_error_stderr(&bare_toplevel.stderr);
    assert!(
        stderr.contains("this operation must be run in a work tree"),
        "stderr={stderr}"
    );
    assert_eq!(report.error_code, "LBR-REPO-003");

    // 2. With `GIT_DIR` + `GIT_WORK_TREE` over `core.bare=true`:
    let env_pair = [
        ("GIT_DIR", bare.to_str().expect("utf-8 bare")),
        ("GIT_WORK_TREE", wt.to_str().expect("utf-8 wt")),
    ];
    let env_bare =
        run_libra_command_with_env(&["rev-parse", "--is-bare-repository"], &wt, &env_pair);
    assert_cli_success(&env_bare, "GIT_WORK_TREE --is-bare-repository");
    assert_eq!(String::from_utf8_lossy(&env_bare.stdout).trim(), "false");

    let env_inside =
        run_libra_command_with_env(&["rev-parse", "--is-inside-work-tree"], &wt, &env_pair);
    assert_cli_success(&env_inside, "GIT_WORK_TREE --is-inside-work-tree inside wt");
    assert_eq!(String::from_utf8_lossy(&env_inside.stdout).trim(), "true");

    let env_outside =
        run_libra_command_with_env(&["rev-parse", "--is-inside-work-tree"], &outside, &env_pair);
    assert_cli_success(
        &env_outside,
        "GIT_WORK_TREE --is-inside-work-tree outside wt",
    );
    assert_eq!(String::from_utf8_lossy(&env_outside.stdout).trim(), "false");

    let env_toplevel =
        run_libra_command_with_env(&["rev-parse", "--show-toplevel"], &outside, &env_pair);
    assert_cli_success(&env_toplevel, "GIT_WORK_TREE --show-toplevel");
    assert_show_toplevel_stdout_eq(&env_toplevel, &wt);

    // 3. With `--git-dir` + `--work-tree` CLI flags over `core.bare=true`:
    let cli_bare = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().expect("utf-8 bare"),
            "--work-tree",
            wt.to_str().expect("utf-8 wt"),
            "rev-parse",
            "--is-bare-repository",
        ],
        &wt,
    );
    assert_cli_success(&cli_bare, "--work-tree --is-bare-repository");
    assert_eq!(String::from_utf8_lossy(&cli_bare.stdout).trim(), "false");

    let cli_inside = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().expect("utf-8 bare"),
            "--work-tree",
            wt.to_str().expect("utf-8 wt"),
            "rev-parse",
            "--is-inside-work-tree",
        ],
        &wt,
    );
    assert_cli_success(&cli_inside, "--work-tree --is-inside-work-tree");
    assert_eq!(String::from_utf8_lossy(&cli_inside.stdout).trim(), "true");

    // 4. Precedence: explicit `--work-tree` beats global `--bare`.
    let storage = src.join(".libra");
    let bare_only = run_libra_command(&["--bare", "rev-parse", "--is-bare-repository"], &storage);
    assert_cli_success(&bare_only, "--bare --is-bare-repository");
    assert_eq!(String::from_utf8_lossy(&bare_only.stdout).trim(), "true");

    let bare_toplevel_err =
        run_libra_command(&["--bare", "rev-parse", "--show-toplevel"], &storage);
    assert!(!bare_toplevel_err.status.success());
    let (stderr, report) = parse_cli_error_stderr(&bare_toplevel_err.stderr);
    assert!(
        stderr.contains("this operation must be run in a work tree"),
        "stderr={stderr}"
    );
    assert_eq!(report.error_code, "LBR-REPO-003");

    let wt_beats_bare = run_libra_command(
        &[
            "--bare",
            "--work-tree",
            src.to_str().expect("utf-8 src"),
            "rev-parse",
            "--is-bare-repository",
        ],
        &storage,
    );
    assert_cli_success(&wt_beats_bare, "--bare --work-tree --is-bare-repository");
    assert_eq!(
        String::from_utf8_lossy(&wt_beats_bare.stdout).trim(),
        "false"
    );
}
