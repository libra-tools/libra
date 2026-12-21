//! Integration tests for `symbolic-ref`.

use super::*;

#[test]
fn symbolic_ref_head_prints_full_ref() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["symbolic-ref", "HEAD"], repo.path());
    assert_cli_success(&output, "symbolic-ref HEAD");

    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "refs/heads/main"
    );
}

#[test]
fn symbolic_ref_quiet_success_still_prints_target() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["symbolic-ref", "--quiet", "HEAD"], repo.path());
    assert_cli_success(&output, "symbolic-ref --quiet HEAD");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "refs/heads/main"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn symbolic_ref_global_quiet_suppresses_successful_target() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--quiet", "symbolic-ref", "HEAD"], repo.path());
    assert_cli_success(&output, "libra --quiet symbolic-ref HEAD");
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn symbolic_ref_short_head_prints_branch_name() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["symbolic-ref", "--short", "HEAD"], repo.path());
    assert_cli_success(&output, "symbolic-ref --short HEAD");

    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "main");
}

#[test]
fn symbolic_ref_json_reports_read_target() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--json", "symbolic-ref", "HEAD"], repo.path());
    assert_cli_success(&output, "symbolic-ref --json HEAD");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "symbolic-ref");
    assert_eq!(json["data"]["action"], "read");
    assert_eq!(json["data"]["name"], "HEAD");
    assert_eq!(json["data"]["target"], "refs/heads/main");
    assert_eq!(json["data"]["short"], "main");
}

#[test]
fn symbolic_ref_set_head_to_existing_branch() {
    let repo = create_committed_repo_via_cli();

    let branch_output = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch_output, "branch feature");

    let output = run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/feature"], repo.path());
    assert_cli_success(&output, "symbolic-ref HEAD refs/heads/feature");
    assert!(
        output.stdout.is_empty(),
        "set form should be silent on success, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let current = run_libra_command(&["symbolic-ref", "--short", "HEAD"], repo.path());
    assert_cli_success(&current, "symbolic-ref --short HEAD after set");
    assert_eq!(String::from_utf8_lossy(&current.stdout).trim(), "feature");
}

#[test]
fn symbolic_ref_detached_head_returns_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let detach = run_libra_command(&["switch", "--detach", "HEAD"], repo.path());
    assert_cli_success(&detach, "switch --detach HEAD");

    let output = run_libra_command(&["symbolic-ref", "HEAD"], repo.path());
    assert!(!output.status.success(), "detached HEAD should fail");

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("HEAD is not a symbolic ref"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn symbolic_ref_quiet_detached_head_exits_silently() {
    let repo = create_committed_repo_via_cli();

    let detach = run_libra_command(&["switch", "--detach", "HEAD"], repo.path());
    assert_cli_success(&detach, "switch --detach HEAD");

    let output = run_libra_command(&["symbolic-ref", "--quiet", "HEAD"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(1),
        "quiet detached HEAD should exit with status 1"
    );
    assert!(
        output.stdout.is_empty(),
        "quiet detached HEAD should not write stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "quiet detached HEAD should not write stderr, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn symbolic_ref_json_quiet_detached_head_reports_structured_error() {
    let repo = create_committed_repo_via_cli();

    let detach = run_libra_command(&["switch", "--detach", "HEAD"], repo.path());
    assert_cli_success(&detach, "switch --detach HEAD");

    let output = run_libra_command(&["--json", "symbolic-ref", "--quiet", "HEAD"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(1),
        "json quiet detached HEAD should preserve the quiet exit code"
    );
    assert!(
        output.stdout.is_empty(),
        "json quiet detached HEAD should not write stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.is_empty(),
        "json mode should emit only the structured error envelope, got: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 1);
    assert_eq!(report.message, "HEAD is not a symbolic ref");
    assert!(
        report.hints.is_empty(),
        "quiet mode should suppress guidance hints"
    );
}

#[test]
fn symbolic_ref_outside_repo_reports_repo_not_found() {
    let dir = tempdir().expect("failed to create non-repo directory");

    let output = run_libra_command(&["symbolic-ref", "HEAD"], dir.path());
    assert!(
        !output.status.success(),
        "symbolic-ref outside repo should fail"
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("not a libra repository"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-REPO-001");
}

/// `libra symbolic-ref --help` surfaces the EXAMPLES banner so users
/// see the read, short-read, set, quiet, and JSON forms without
/// reading the design doc. Cross-cutting `--help` EXAMPLES rollout
/// per `docs/development/commands/_general.md` item B.
#[test]
fn test_symbolic_ref_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for symbolic-ref --help");
    let output = run_libra_command(&["symbolic-ref", "--help"], repo.path());
    assert!(
        output.status.success(),
        "symbolic-ref --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "symbolic-ref --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra symbolic-ref HEAD",
        "libra symbolic-ref --short HEAD",
        "libra symbolic-ref HEAD refs/heads/main",
        "libra symbolic-ref -q HEAD",
        "libra symbolic-ref --json HEAD",
    ] {
        assert!(
            stdout.contains(invocation),
            "symbolic-ref --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

/// issues/479 SR-01 M-SYMDEL: `-d`/`--delete` is accepted for the git t1401
/// contract and never deletes anything — `HEAD` is refused with git's
/// `deleting 'HEAD' is not allowed`, any other name with `Cannot delete
/// <name>, not a symbolic ref`; both exit 128 and leave state untouched.
#[test]
fn symbolic_ref_delete_matrix() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    let root = repo.path();

    let head_before = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert!(
        head_before.status.success(),
        "read HEAD before delete: {}",
        String::from_utf8_lossy(&head_before.stderr)
    );
    let head_target = String::from_utf8_lossy(&head_before.stdout)
        .trim()
        .to_string();

    for args in [
        vec!["symbolic-ref", "-d", "HEAD"],
        vec!["symbolic-ref", "--delete", "HEAD"],
    ] {
        let out = run_libra_command(&args, root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must exit 128: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("deleting 'HEAD' is not allowed"),
            "{args:?} must print git's message: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // PM-21a: make `main` a real entity branch row before the refused delete,
    // and prove the reference table is untouched by it.
    run_libra_command(&["config", "set", "user.name", "t"], root);
    run_libra_command(&["config", "set", "user.email", "t@t"], root);
    std::fs::write(root.join("seed.txt"), "seed\n").expect("write seed file");
    assert_cli_success(&run_libra_command(&["add", "seed.txt"], root), "add seed");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "seed", "--no-verify"], root),
        "commit seed",
    );
    let snapshot = |root: &std::path::Path| -> String {
        let out = run_libra_command(&["show-ref"], root);
        assert_cli_success(&out, "show-ref snapshot");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let refs_before = snapshot(root);

    // S3: a branch ref name gets the "not a symbolic ref" form (128).
    let branch = run_libra_command(&["symbolic-ref", "-d", "refs/heads/main"], root);
    assert_eq!(branch.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&branch.stderr)
            .contains("Cannot delete refs/heads/main, not a symbolic ref"),
        "branch-name message: {}",
        String::from_utf8_lossy(&branch.stderr)
    );
    assert_eq!(
        snapshot(root),
        refs_before,
        "refs unchanged by the refused delete"
    );

    // S2: an arbitrary name gets the same form.
    let other = run_libra_command(&["symbolic-ref", "--delete", "FOO"], root);
    assert_eq!(other.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&other.stderr).contains("Cannot delete FOO, not a symbolic ref"),
        "FOO message: {}",
        String::from_utf8_lossy(&other.stderr)
    );

    // S4: `-q -d` keeps the fatal (git prints it regardless of -q).
    let quiet = run_libra_command(&["symbolic-ref", "-q", "-d", "FOO"], root);
    assert_eq!(quiet.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&quiet.stderr).contains("Cannot delete FOO, not a symbolic ref"),
        "-q -d keeps the fatal: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );

    // HEAD is unchanged after every refusal.
    let head_after = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert!(
        head_after.status.success(),
        "read HEAD after delete: {}",
        String::from_utf8_lossy(&head_after.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&head_after.stdout).trim(),
        head_target,
        "HEAD must be unchanged"
    );
}

#[test]
fn symbolic_ref_remote_head_read_write_delete() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    run_libra_command(&["config", "set", "user.name", "t"], repo.path());
    run_libra_command(&["config", "set", "user.email", "t@t"], repo.path());
    std::fs::write(repo.path().join("f.txt"), "a\n").expect("write fixture");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], repo.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
        "commit",
    );

    // Seed the remote HEAD row.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/branch1",
            ],
            repo.path(),
        ),
        "seed remote HEAD",
    );
    // AC1: the read prints the same remote's branch ref.
    let read = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], repo.path());
    assert_cli_success(&read, "read remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&read.stdout).trim(),
        "refs/remotes/origin/branch1",
        "AC1"
    );
    // AC2: writing another branch of the same remote takes effect.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            repo.path(),
        ),
        "rewrite remote HEAD",
    );
    let reread = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], repo.path());
    assert_cli_success(&reread, "reread remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&reread.stdout).trim(),
        "refs/remotes/origin/main",
        "AC2"
    );
    // AC3: `-d` removes the row; a later read is a target error.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"],
            repo.path(),
        ),
        "delete remote HEAD",
    );
    let after = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], repo.path());
    assert!(!after.status.success(), "AC3 read must fail");
    assert!(
        String::from_utf8_lossy(&after.stderr).contains("LBR-CLI-003"),
        "AC3 code"
    );
    // AC4/AC5: only the same remote's branch refs are accepted.
    for target in ["refs/remotes/upstream/x", "refs/heads/main"] {
        let bad = run_libra_command(
            &["symbolic-ref", "refs/remotes/origin/HEAD", target],
            repo.path(),
        );
        assert!(!bad.status.success(), "{target} must fail");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-003"),
            "{target} code"
        );
    }
}

#[test]
fn symbolic_ref_heads_symref_read_write_delete() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    run_libra_command(&["config", "set", "user.name", "t"], repo.path());
    run_libra_command(&["config", "set", "user.email", "t@t"], repo.path());
    std::fs::write(repo.path().join("f.txt"), "a\n").expect("write fixture");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], repo.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
        "commit",
    );

    // Set a `refs/heads/*` symbolic ref to a local entity branch.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/a-branch", "refs/heads/main"],
            repo.path(),
        ),
        "set symref",
    );
    let read = run_libra_command(&["symbolic-ref", "refs/heads/a-branch"], repo.path());
    assert_cli_success(&read, "read symref");
    assert_eq!(String::from_utf8_lossy(&read.stdout), "refs/heads/main\n");
    let short = run_libra_command(
        &["symbolic-ref", "--short", "refs/heads/a-branch"],
        repo.path(),
    );
    assert_cli_success(&short, "short symref");
    assert_eq!(String::from_utf8_lossy(&short.stdout), "main\n");

    // Updating retargets the row.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/a-branch",
                "refs/remotes/origin/branch1",
            ],
            repo.path(),
        ),
        "retarget symref",
    );
    let reread = run_libra_command(&["symbolic-ref", "refs/heads/a-branch"], repo.path());
    assert_cli_success(&reread, "reread symref");
    assert_eq!(
        String::from_utf8_lossy(&reread.stdout),
        "refs/remotes/origin/branch1\n"
    );

    // A parent/child D/F collision with an existing direct branch still fails
    // closed with `LBR-CLI-003` (whereas exact-name overwrite is permitted per
    // RBT-04 / DEFER-SY-03).
    let collision = run_libra_command(
        &["symbolic-ref", "refs/heads/main/child", "refs/heads/main"],
        repo.path(),
    );
    assert!(
        !collision.status.success(),
        "D/F branch collision must fail"
    );
    assert!(
        String::from_utf8_lossy(&collision.stderr).contains("LBR-CLI-003"),
        "collision code"
    );

    // Malformed ref targets are rejected fail-closed.
    for target in ["refs/heads/a..b", "refs/heads/bad.lock"] {
        let bad = run_libra_command(&["symbolic-ref", "refs/heads/zz", target], repo.path());
        assert!(!bad.status.success(), "{target} must fail");
        assert!(
            String::from_utf8_lossy(&bad.stderr).contains("LBR-CLI-003"),
            "{target} code"
        );
    }

    // Delete removes the row; a later read fails.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "-d", "refs/heads/a-branch"], repo.path()),
        "delete symref",
    );
    let after = run_libra_command(&["symbolic-ref", "refs/heads/a-branch"], repo.path());
    assert!(!after.status.success(), "read after delete must fail");
    assert!(
        String::from_utf8_lossy(&after.stderr).contains("LBR-CLI-003"),
        "read-after-delete code"
    );
}

#[test]
fn checkout_resolves_a_refs_heads_symref_twice() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    run_libra_command(&["config", "set", "user.name", "t"], repo.path());
    run_libra_command(&["config", "set", "user.email", "t@t"], repo.path());
    std::fs::write(repo.path().join("f.txt"), "a\n").expect("write fixture");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], repo.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
        "commit",
    );
    let head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/a-branch", "refs/heads/main"],
            repo.path(),
        ),
        "set symref",
    );

    for attempt in 1..=2 {
        let out = run_libra_command(&["checkout", "-f", "a-branch"], repo.path());
        assert_cli_success(&out, &format!("checkout #{attempt}"));
        let status = run_libra_command(&["status", "--branch", "--short"], repo.path());
        let text = String::from_utf8_lossy(&status.stdout).to_string();
        assert!(text.contains("HEAD (detached"), "attempt {attempt}: {text}");
    }
    let resolved = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_eq!(String::from_utf8_lossy(&resolved.stdout).trim(), head);
}

// =========================================================================
// Issue #556 — SY-02: generic non-HEAD create and recursive / no-recurse read
// =========================================================================

#[test]
fn sy02_create_and_read_dangling() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let set = run_libra_command(
        &["symbolic-ref", "refs/heads/dangling-symref", "nowhere"],
        root,
    );
    assert_cli_success(&set, "create dangling symref");
    assert!(set.stdout.is_empty(), "set must be silent in human mode");

    let read = run_libra_command(&["symbolic-ref", "refs/heads/dangling-symref"], root);
    assert_cli_success(&read, "read dangling symref");
    assert_eq!(String::from_utf8_lossy(&read.stdout), "nowhere\n");
}

#[test]
fn sy02_root_name_is_worktree_scoped() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let wt_parent = tempdir().expect("tempdir for linked worktree");
    let wt_path = wt_parent.path().join("wt-1");

    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt1",
                "--path",
                wt_path.to_str().unwrap(),
                "--new-branch",
                "wt-branch",
            ],
            root,
        ),
        "worktree add",
    );

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/main-missing"],
            root,
        ),
        "set DANGLING_HEAD in main",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/wt-missing"],
            &wt_path,
        ),
        "set DANGLING_HEAD in linked worktree",
    );

    let main_read = run_libra_command(&["symbolic-ref", "DANGLING_HEAD"], root);
    assert_cli_success(&main_read, "read DANGLING_HEAD in main");
    assert_eq!(
        String::from_utf8_lossy(&main_read.stdout),
        "refs/heads/main-missing\n"
    );

    let wt_read = run_libra_command(&["symbolic-ref", "DANGLING_HEAD"], &wt_path);
    assert_cli_success(&wt_read, "read DANGLING_HEAD in linked worktree");
    assert_eq!(
        String::from_utf8_lossy(&wt_read.stdout),
        "refs/heads/wt-missing\n"
    );
}

#[test]
fn sy02_shared_refs_visible_in_linked_worktree() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let wt_parent = tempdir().expect("tempdir for linked worktree");
    let wt_path = wt_parent.path().join("wt-shared");

    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wtshared",
                "--path",
                wt_path.to_str().unwrap(),
                "--new-branch",
                "wt-shared-branch",
            ],
            root,
        ),
        "worktree add",
    );

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/shared-alias", "refs/heads/main"],
            root,
        ),
        "create shared symref in main",
    );

    let from_wt = run_libra_command(&["symbolic-ref", "refs/heads/shared-alias"], &wt_path);
    assert_cli_success(&from_wt, "read shared symref from linked worktree");
    assert_eq!(
        String::from_utf8_lossy(&from_wt.stdout),
        "refs/heads/main\n"
    );

    // Updating from the linked worktree updates the shared entry visible in main.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/shared-alias",
                "refs/heads/wt-shared-branch",
            ],
            &wt_path,
        ),
        "update shared symref from linked worktree",
    );
    let from_main = run_libra_command(&["symbolic-ref", "refs/heads/shared-alias"], root);
    assert_cli_success(&from_main, "read updated shared symref from main");
    assert_eq!(
        String::from_utf8_lossy(&from_main.stdout),
        "refs/heads/wt-shared-branch\n"
    );
}

#[test]
fn sy02_self_reference_default_read_fails() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/self-reference",
                "refs/heads/self-reference",
            ],
            root,
        ),
        "create self-reference symref",
    );

    let read = run_libra_command(&["symbolic-ref", "refs/heads/self-reference"], root);
    assert_eq!(
        read.status.code(),
        Some(128),
        "recursive read of self-reference must exit 128, stderr={}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert!(read.stdout.is_empty());
    assert!(String::from_utf8_lossy(&read.stderr).contains("LBR-CLI-003"));
}

#[test]
fn sy02_no_recurse_returns_immediate_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/self-reference",
                "refs/heads/self-reference",
            ],
            root,
        ),
        "create self-reference",
    );
    let self_out = run_libra_command(
        &["symbolic-ref", "--no-recurse", "refs/heads/self-reference"],
        root,
    );
    assert_cli_success(&self_out, "--no-recurse on self-reference");
    assert_eq!(
        String::from_utf8_lossy(&self_out.stdout),
        "refs/heads/self-reference\n"
    );

    // Multi-hop chain: default resolves to terminal, `--no-recurse` returns immediate hop.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/hop1", "refs/heads/hop2"],
            root,
        ),
        "create hop1",
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "refs/heads/hop2", "nowhere"], root),
        "create hop2",
    );
    let immediate = run_libra_command(&["symbolic-ref", "--no-recurse", "refs/heads/hop1"], root);
    assert_cli_success(&immediate, "--no-recurse hop1");
    assert_eq!(
        String::from_utf8_lossy(&immediate.stdout),
        "refs/heads/hop2\n"
    );
    let recursive = run_libra_command(&["symbolic-ref", "refs/heads/hop1"], root);
    assert_cli_success(&recursive, "default recursive hop1");
    assert_eq!(String::from_utf8_lossy(&recursive.stdout), "nowhere\n");
}

#[test]
fn sy02_default_read_crosses_head_forms() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Generic -> local HEAD -> refs/heads/main.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "refs/heads/via-head", "HEAD"], root),
        "create via-head",
    );
    let via_head = run_libra_command(&["symbolic-ref", "refs/heads/via-head"], root);
    assert_cli_success(&via_head, "read via-head");
    assert_eq!(
        String::from_utf8_lossy(&via_head.stdout),
        "refs/heads/main\n"
    );

    // Generic -> remote HEAD -> refs/remotes/origin/main.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "create remote HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/via-remote-head",
                "refs/remotes/origin/HEAD",
            ],
            root,
        ),
        "create via-remote-head",
    );
    let via_remote = run_libra_command(&["symbolic-ref", "refs/heads/via-remote-head"], root);
    assert_cli_success(&via_remote, "read via-remote-head");
    assert_eq!(
        String::from_utf8_lossy(&via_remote.stdout),
        "refs/remotes/origin/main\n"
    );
}

#[test]
fn sy02_write_validation_and_direct_conflict_zero_write() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();

    // Invalid names, reserved pseudo-refs, invalid targets, direct conflict, hierarchy conflicts.
    assert_cli_success(
        &run_libra_command(&["branch", "dir/child"], root),
        "create branch dir/child",
    );
    let invalid_cases: &[(&str, &str, &str)] = &[
        ("empty-name", "", "refs/heads/main"),
        ("bad-name-dotdot", "refs/heads/a..b", "refs/heads/main"),
        ("lowercase-root", "lowercase_root", "refs/heads/main"),
        ("reserved-orig-head", "ORIG_HEAD", "refs/heads/main"),
        ("reserved-merge-head", "MERGE_HEAD", "refs/heads/main"),
        ("empty-target", "refs/heads/sym1", ""),
        ("bad-target-lock", "refs/heads/sym1", "refs/heads/foo.lock"),
        ("parent-of-direct-branch", "refs/heads/dir", "nowhere"),
        (
            "child-of-direct-branch",
            "refs/heads/dir/child/sub",
            "nowhere",
        ),
    ];

    for (label, name, target) in invalid_cases {
        let out = run_libra_command(&["symbolic-ref", name, target], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{label}: expected exit 128, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
            "{label}: expected LBR-CLI-003, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Verify zero unintended writes: none of the invalid names exist as symbolic refs, and `main` / `dir/child` remain intact.
    for probe in [
        "refs/heads/sym1",
        "refs/heads/dir",
        "refs/heads/dir/child/sub",
    ] {
        let read = run_libra_command(&["symbolic-ref", probe], root);
        assert_eq!(read.status.code(), Some(128), "{probe} must not exist");
    }
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim(),
        head_before
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/dir/child"], root).stdout
        )
        .trim(),
        head_before
    );
}

#[test]
fn sy02_upstream_fixture_map() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // TC-0228 setup: dangling-symref -> nowhere.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/dangling-symref", "nowhere"],
            root,
        ),
        "TC-0228 setup",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/heads/dangling-symref"], root).stdout
        ),
        "nowhere\n"
    );

    // TC-0229 setup: self-reference -> refs/heads/self-reference.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/self-reference",
                "refs/heads/self-reference",
            ],
            root,
        ),
        "TC-0229 setup",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["symbolic-ref", "--no-recurse", "refs/heads/self-reference"],
                root
            )
            .stdout
        ),
        "refs/heads/self-reference\n"
    );

    // TC-0239 setup: broken_symref -> refs/heads/i_am_broken.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "TC-0239 setup",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/heads/broken_symref"], root).stdout
        ),
        "refs/heads/i_am_broken\n"
    );

    // TC-0251 setup: topic -> refs/heads/main.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/topic", "refs/heads/main"],
            root,
        ),
        "TC-0251 setup",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/heads/topic"], root).stdout
        ),
        "refs/heads/main\n"
    );

    // TC-3298 setup: root-level DANGLING_HEAD -> refs/heads/nonexistent.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/nonexistent"],
            root,
        ),
        "TC-3298 setup",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "DANGLING_HEAD"], root).stdout
        ),
        "refs/heads/nonexistent\n"
    );
}

// =========================================================================
// Issue #556 — SY-08: generic delete and missing/quiet/JSON error contract
// =========================================================================

#[test]
fn sy08_delete_generic_symbolic_ref() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "refs/heads/del-short", "nowhere"], root),
        "seed del-short",
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "refs/heads/del-long", "nowhere"], root),
        "seed del-long",
    );

    let d1 = run_libra_command(&["symbolic-ref", "-d", "refs/heads/del-short"], root);
    assert_cli_success(&d1, "delete via -d");
    assert!(d1.stdout.is_empty(), "-d must emit zero stdout");

    let d2 = run_libra_command(&["symbolic-ref", "--delete", "refs/heads/del-long"], root);
    assert_cli_success(&d2, "delete via --delete");
    assert!(d2.stdout.is_empty(), "--delete must emit zero stdout");

    for gone in ["refs/heads/del-short", "refs/heads/del-long"] {
        let read = run_libra_command(&["symbolic-ref", gone], root);
        assert_eq!(read.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&read.stderr)
                .contains(&format!("ref {gone} is not a symbolic ref"))
        );
    }
}

#[test]
fn sy08_delete_root_ref_is_scoped() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let wt_parent = tempdir().expect("tempdir for linked worktree");
    let wt_path = wt_parent.path().join("wt-del");

    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wtdel",
                "--path",
                wt_path.to_str().unwrap(),
                "--new-branch",
                "wt-del-branch",
            ],
            root,
        ),
        "worktree add",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/main-x"],
            root,
        ),
        "seed main DANGLING_HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/wt-x"],
            &wt_path,
        ),
        "seed wt DANGLING_HEAD",
    );

    // Deleting in linked worktree removes ONLY the linked worktree row.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "-d", "DANGLING_HEAD"], &wt_path),
        "delete DANGLING_HEAD in linked worktree",
    );
    let wt_after = run_libra_command(&["symbolic-ref", "DANGLING_HEAD"], &wt_path);
    assert_eq!(wt_after.status.code(), Some(128));

    let main_after = run_libra_command(&["symbolic-ref", "DANGLING_HEAD"], root);
    assert_cli_success(&main_after, "main DANGLING_HEAD must remain intact");
    assert_eq!(
        String::from_utf8_lossy(&main_after.stdout),
        "refs/heads/main-x\n"
    );
}

#[test]
fn sy08_delete_direct_and_missing_ref_contract() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim()
            .to_string();

    for name in ["refs/heads/main", "FOO", "refs/heads/no-such-ref"] {
        let out = run_libra_command(&["symbolic-ref", "-d", name], root);
        assert_eq!(out.status.code(), Some(128), "delete {name} must exit 128");
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("Cannot delete {name}, not a symbolic ref")),
            "delete {name} stderr={stderr}"
        );
        assert!(stderr.contains("LBR-CLI-003"), "delete {name} code");
    }

    // Direct branch `main` must be untouched.
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim(),
        main_oid
    );

    // SR-01: `-d HEAD` remains permanently refused with exit 128.
    let head_del = run_libra_command(&["symbolic-ref", "-d", "HEAD"], root);
    assert_eq!(head_del.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&head_del.stderr).contains("deleting 'HEAD' is not allowed"));
}

#[test]
fn sy08_missing_plain_read_exit128() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let out = run_libra_command(&["symbolic-ref", "FOO"], root);
    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ref FOO is not a symbolic ref"), "{stderr}");
    assert!(stderr.contains("LBR-CLI-003"), "{stderr}");
}

#[test]
fn sy08_missing_short_read_exit128() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let out = run_libra_command(&["symbolic-ref", "--short", "FOO"], root);
    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ref FOO is not a symbolic ref"), "{stderr}");
    assert!(stderr.contains("LBR-CLI-003"), "{stderr}");
}

#[test]
fn sy08_missing_quiet_exit1_silent() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for name in ["FOO", "refs/heads/main"] {
        let out = run_libra_command(&["symbolic-ref", "-q", name], root);
        assert_eq!(
            out.status.code(),
            Some(1),
            "quiet read of {name} must exit 1"
        );
        assert!(out.stdout.is_empty(), "quiet stdout must be empty");
        assert!(out.stderr.is_empty(), "quiet stderr must be empty");
    }
}

#[test]
fn sy08_missing_json_quiet_structured_error() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for name in ["FOO", "refs/heads/main"] {
        let out = run_libra_command(&["--json", "symbolic-ref", "-q", name], root);
        assert_eq!(
            out.status.code(),
            Some(1),
            "json quiet read of {name} must exit 1"
        );
        assert!(out.stdout.is_empty(), "json quiet stdout must be empty");
        let (human, report) = parse_cli_error_stderr(&out.stderr);
        assert!(
            human.is_empty(),
            "json quiet must emit only JSON envelope, got human: {human}"
        );
        assert_eq!(report.error_code, "LBR-CLI-003");
        assert_eq!(report.exit_code, 1);
        assert!(
            report
                .message
                .contains(&format!("ref {name} is not a symbolic ref")),
            "unexpected message: {}",
            report.message
        );
    }
}

#[test]
fn sy08_delete_storage_fault_zero_write() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "refs/heads/fault-sym", "nowhere"], root),
        "seed fault-sym",
    );

    let db_path = root.join(".libra").join("libra.db");
    if db_path.exists() {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let url = format!("sqlite://{}?mode=rw", db_path.display());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url.clone());
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "CREATE TRIGGER sy08_del_fault BEFORE DELETE ON symbolic_reference BEGIN SELECT RAISE(ABORT, 'sy08-injected-delete-fault'); END;"
                    .to_string(),
            ))
            .await
            .expect("install delete fault trigger");
            let _ = db.close().await;
        });

        let out = run_libra_command(&["symbolic-ref", "-d", "refs/heads/fault-sym"], root);
        assert!(!out.status.success(), "delete must fail under DB fault");
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("sy08-injected-delete-fault"),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Drop trigger and verify row is completely unchanged.
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "DROP TRIGGER sy08_del_fault".to_string(),
            ))
            .await
            .expect("drop fault trigger");
            let _ = db.close().await;
        });
    } else {
        // Redb backend: verify read-only git.redb fails closed with zero writes.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let redb_dir = root.join(".libra").join("redb");
            let git_redb = std::fs::read_dir(&redb_dir)
                .expect("read redb dir")
                .filter_map(Result::ok)
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("git.") && n.ends_with(".redb"))
                })
                .expect("locate git.*.redb");
            let orig_mode = std::fs::metadata(&git_redb).unwrap().permissions().mode();
            std::fs::set_permissions(&git_redb, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444");
            let out = run_libra_command(&["symbolic-ref", "-d", "refs/heads/fault-sym"], root);
            std::fs::set_permissions(&git_redb, std::fs::Permissions::from_mode(orig_mode))
                .expect("restore permissions");
            assert!(
                !out.status.success(),
                "delete on read-only git.redb must fail"
            );
            assert!(out.stdout.is_empty());
        }
    }

    let read = run_libra_command(&["symbolic-ref", "refs/heads/fault-sym"], root);
    assert_cli_success(&read, "fault-sym must remain intact after failed delete");
    assert_eq!(String::from_utf8_lossy(&read.stdout), "nowhere\n");
}

#[test]
fn sy08_upstream_fixture_map() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // TC-0228 / TC-0229 delete preconditions + TC-3298 post-delete read.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/dangling-symref", "nowhere"],
            root,
        ),
        "seed TC-0228",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/self-reference",
                "refs/heads/self-reference",
            ],
            root,
        ),
        "seed TC-0229",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/nonexistent"],
            root,
        ),
        "seed TC-3298",
    );

    for name in [
        "refs/heads/dangling-symref",
        "refs/heads/self-reference",
        "DANGLING_HEAD",
    ] {
        assert_cli_success(
            &run_libra_command(&["symbolic-ref", "-d", name], root),
            &format!("delete {name}"),
        );
        let after = run_libra_command(&["symbolic-ref", name], root);
        assert_eq!(after.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&after.stderr)
                .contains(&format!("ref {name} is not a symbolic ref"))
        );
    }
}

// =========================================================================
// Issue #556 — SY-03: remote HEAD symbolic form & cross-plan update-ref guard
// =========================================================================

#[test]
fn sy03_remote_head_create() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let out = run_libra_command(
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
        root,
    );
    assert_cli_success(&out, "create remote HEAD");
    assert!(out.stdout.is_empty());

    let read = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&read, "read created remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&read.stdout),
        "refs/remotes/origin/main\n"
    );
}

#[test]
fn sy03_remote_head_update() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "initial set",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release/v2",
            ],
            root,
        ),
        "update remote HEAD",
    );
    let read = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&read, "read updated remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&read.stdout),
        "refs/remotes/origin/release/v2\n"
    );
}

#[test]
fn sy03_remote_head_read_and_no_recurse() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/alias",
            ],
            root,
        ),
        "set remote HEAD -> alias",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/alias",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "set origin/alias -> origin/main",
    );

    let no_rec = run_libra_command(
        &["symbolic-ref", "--no-recurse", "refs/remotes/origin/HEAD"],
        root,
    );
    assert_cli_success(&no_rec, "--no-recurse remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&no_rec.stdout),
        "refs/remotes/origin/alias\n"
    );

    let rec = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&rec, "recursive remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&rec.stdout),
        "refs/remotes/origin/main\n"
    );
}

#[test]
fn sy03_remote_head_dangling_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/does-not-exist",
            ],
            root,
        ),
        "set remote HEAD to dangling same-remote branch",
    );
    let read = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&read, "read dangling remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&read.stdout),
        "refs/remotes/origin/does-not-exist\n"
    );
}

#[test]
fn sy03_remote_head_target_validation() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for (label, target) in [
        ("empty-branch", "refs/remotes/origin/"),
        ("non-remotes-local", "refs/heads/main"),
        ("non-remotes-bare", "nowhere"),
        ("cross-remote", "refs/remotes/upstream/main"),
        ("invalid-branch-dotdot", "refs/remotes/origin/a..b"),
        ("invalid-branch-head", "refs/remotes/origin/HEAD"),
    ] {
        let out = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD", target], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{label}: expected exit 128, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
            "{label}: expected LBR-CLI-003"
        );
    }

    // Zero writes: origin/HEAD must still not exist.
    let read = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_eq!(read.status.code(), Some(128));
}

#[test]
fn sy03_remote_head_delete_and_isolation() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "seed origin/HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/upstream/HEAD",
                "refs/remotes/upstream/trunk",
            ],
            root,
        ),
        "seed upstream/HEAD",
    );

    let del = run_libra_command(&["symbolic-ref", "-d", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&del, "delete origin/HEAD");
    assert!(del.stdout.is_empty());

    // Deleting a missing remote HEAD fails with exit 128 non-symbolic contract.
    let del_again = run_libra_command(&["symbolic-ref", "-d", "refs/remotes/origin/HEAD"], root);
    assert_eq!(del_again.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&del_again.stderr)
            .contains("Cannot delete refs/remotes/origin/HEAD, not a symbolic ref")
    );

    // Other remote HEAD and local HEAD remain completely unaffected.
    let upstream = run_libra_command(&["symbolic-ref", "refs/remotes/upstream/HEAD"], root);
    assert_cli_success(&upstream, "upstream/HEAD unaffected");
    assert_eq!(
        String::from_utf8_lossy(&upstream.stdout),
        "refs/remotes/upstream/trunk\n"
    );
    let local_head = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert_cli_success(&local_head, "local HEAD unaffected");
    assert_eq!(
        String::from_utf8_lossy(&local_head.stdout),
        "refs/heads/main\n"
    );
}

/// Mandatory cross-plan joint contract (SY-03 x #541 URM-01):
/// Create a REAL direct `refs/remotes/origin/HEAD` via `update-ref`, then verify
/// `symbolic-ref` set / read / delete ALL fail closed while preserving the direct
/// OID and reflog intact.
#[test]
fn sy03_direct_remote_head_symbolic_ref_rejected() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Create REAL direct remote HEAD via `update-ref`.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/HEAD", &head_oid], root),
        "update-ref create direct remote HEAD",
    );
    let reflog_before = String::from_utf8_lossy(
        &run_libra_command(
            &["--json", "reflog", "show", "refs/remotes/origin/HEAD"],
            root,
        )
        .stdout,
    )
    .to_string();

    // 1. `symbolic-ref read` rejected (not symbolic, does NOT emit OID).
    let read_err = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_eq!(read_err.status.code(), Some(128));
    assert!(read_err.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&read_err.stderr).contains(&head_oid));

    // 2. `symbolic-ref -d` rejected (does NOT delete direct row).
    let del_err = run_libra_command(&["symbolic-ref", "-d", "refs/remotes/origin/HEAD"], root);
    assert_eq!(del_err.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&del_err.stderr)
            .contains("Cannot delete refs/remotes/origin/HEAD, not a symbolic ref")
    );

    // Direct OID and reflog are completely preserved after rejected read/delete!
    let verify = run_libra_command_with_stdin(
        &["update-ref", "--stdin"],
        root,
        &format!("verify refs/remotes/origin/HEAD {head_oid}\n"),
    );
    assert_cli_success(&verify, "direct remote HEAD OID must be preserved");
    let reflog_after = String::from_utf8_lossy(
        &run_libra_command(
            &["--json", "reflog", "show", "refs/remotes/origin/HEAD"],
            root,
        )
        .stdout,
    )
    .to_string();
    assert_eq!(
        reflog_after, reflog_before,
        "remote HEAD reflog must be unchanged"
    );

    // 3. RBT-04 (DEFER-SY-03): `symbolic-ref set` atomically replaces the
    // direct remote HEAD with a symbolic remote HEAD.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "symbolic-ref overwrites direct remote HEAD",
    );
    let read_ok = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&read_ok, "read replaced symbolic remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&read_ok.stdout).trim(),
        "refs/remotes/origin/main"
    );
}

/// SY-03 + RBT-02 + RBT-04 contract: on a symbolic remote HEAD
/// (`refs/remotes/origin/HEAD -> refs/remotes/origin/main`), `update-ref`
/// dereferences through the symref by default (updating `refs/remotes/origin/main`
/// while preserving `refs/remotes/origin/HEAD`), `--no-deref` replaces the
/// symref directly with a direct OID, and `symbolic-ref` atomically restores it
/// back to a symbolic ref (`DEFER-SY-03`).
#[test]
fn sy03_symbolic_remote_head_update_ref_deref_and_noderef() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Create REAL symbolic remote HEAD via `symbolic-ref`.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "symbolic-ref create remote HEAD",
    );

    // 1. Default `update-ref refs/remotes/origin/HEAD <oid>` dereferences to `refs/remotes/origin/main`.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/HEAD", &head_oid], root),
        "update-ref deref symbolic remote HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root).stdout
        ),
        "refs/remotes/origin/main\n"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], root).stdout
        )
        .trim(),
        head_oid
    );

    // 2. `update-ref --no-deref refs/remotes/origin/HEAD <oid>` overwrites the symref with a direct OID.
    assert_cli_success(
        &run_libra_command(
            &[
                "update-ref",
                "--no-deref",
                "refs/remotes/origin/HEAD",
                &head_oid,
            ],
            root,
        ),
        "update-ref --no-deref symbolic remote HEAD",
    );
    let read_direct = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert!(
        !read_direct.status.success(),
        "remote HEAD should now be direct after --no-deref update"
    );

    // 3. `symbolic-ref` atomically replaces the direct remote HEAD back to symbolic (RBT-04).
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "symbolic-ref restore symbolic remote HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root).stdout
        ),
        "refs/remotes/origin/main\n"
    );
}

#[test]
fn sy03_remote_head_fault_is_fail_closed() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "seed origin/HEAD",
    );

    let db_path = root.join(".libra").join("libra.db");
    if db_path.exists() {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let url = format!("sqlite://{}?mode=rw", db_path.display());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url.clone());
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "CREATE TRIGGER sy03_ref_fault BEFORE UPDATE ON reference WHEN NEW.kind = 'Head' AND NEW.remote = 'origin' BEGIN SELECT RAISE(ABORT, 'sy03-injected-fault'); END;"
                    .to_string(),
            ))
            .await
            .expect("install update fault trigger");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "CREATE TRIGGER sy03_del_fault BEFORE DELETE ON reference WHEN OLD.kind = 'Head' AND OLD.remote = 'origin' BEGIN SELECT RAISE(ABORT, 'sy03-injected-del-fault'); END;"
                    .to_string(),
            ))
            .await
            .expect("install delete fault trigger");
            let _ = db.close().await;
        });

        let upd = run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/other",
            ],
            root,
        );
        assert!(!upd.status.success(), "update must fail under DB fault");

        let del = run_libra_command(&["symbolic-ref", "-d", "refs/remotes/origin/HEAD"], root);
        assert!(!del.status.success(), "delete must fail under DB fault");

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "DROP TRIGGER sy03_ref_fault; DROP TRIGGER sy03_del_fault;".to_string(),
            ))
            .await
            .expect("drop triggers");
            let _ = db.close().await;
        });
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let redb_dir = root.join(".libra").join("redb");
            let git_redb = std::fs::read_dir(&redb_dir)
                .expect("read redb dir")
                .filter_map(Result::ok)
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("git.") && n.ends_with(".redb"))
                })
                .expect("locate git.*.redb");
            let orig_mode = std::fs::metadata(&git_redb).unwrap().permissions().mode();
            std::fs::set_permissions(&git_redb, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444");
            let upd = run_libra_command(
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/other",
                ],
                root,
            );
            let del = run_libra_command(&["symbolic-ref", "-d", "refs/remotes/origin/HEAD"], root);
            std::fs::set_permissions(&git_redb, std::fs::Permissions::from_mode(orig_mode))
                .expect("restore permissions");
            assert!(!upd.status.success());
            assert!(!del.status.success());
        }
    }

    let after = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&after, "origin/HEAD must stay at origin/main");
    assert_eq!(
        String::from_utf8_lossy(&after.stdout),
        "refs/remotes/origin/main\n"
    );
}

#[test]
fn sy03_upstream_fixture_map() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // TC-0199 fixture: register origin remote + seed remote branch + symbolic
    // origin/HEAD + another remote + local HEAD.
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "https://example.com/origin.git"],
            root,
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", &head_oid], root),
        "seed refs/remotes/origin/main",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/other/HEAD",
                "refs/remotes/other/dev",
            ],
            root,
        ),
        "seed other/HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "TC-0199 set origin/HEAD",
    );

    let br = run_libra_command(&["branch", "-r"], root);
    assert_cli_success(&br, "branch -r");
    let br_out = String::from_utf8_lossy(&br.stdout);
    assert!(
        br_out.contains("origin/HEAD -> origin/main"),
        "expected origin/HEAD -> origin/main in branch -r:\n{br_out}"
    );

    // Other remote HEAD & local HEAD untouched.
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/remotes/other/HEAD"], root).stdout
        ),
        "refs/remotes/other/dev\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], root).stdout),
        "refs/heads/main\n"
    );
}

// =========================================================================
// Issue #556 — SY-10: non-HEAD `--short` output (TC-3158..TC-3161)
// =========================================================================

#[test]
fn sy10_generic_short_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/hop1", "refs/heads/hop2"],
            root,
        ),
        "hop1",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/hop2", "refs/heads/main"],
            root,
        ),
        "hop2",
    );
    let out = run_libra_command(&["symbolic-ref", "--short", "refs/heads/hop1"], root);
    assert_cli_success(&out, "--short generic chain");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "main\n");
}

#[test]
fn sy10_remote_head_short_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "set origin/HEAD",
    );
    let out = run_libra_command(
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        root,
    );
    assert_cli_success(&out, "--short remote HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "origin/main\n");
}

#[test]
fn sy10_dangling_short_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "DANGLING_HEAD", "refs/heads/missing-branch"],
            root,
        ),
        "set DANGLING_HEAD",
    );
    let out = run_libra_command(&["symbolic-ref", "--short", "DANGLING_HEAD"], root);
    assert_cli_success(&out, "--short DANGLING_HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "missing-branch\n");

    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "BARE_DANGLING", "nowhere"], root),
        "set BARE_DANGLING",
    );
    let bare = run_libra_command(&["symbolic-ref", "--short", "BARE_DANGLING"], root);
    assert_cli_success(&bare, "--short BARE_DANGLING");
    assert_eq!(String::from_utf8_lossy(&bare.stdout), "nowhere\n");
}

#[test]
fn sy10_short_utf8() {
    // TC-3158: UTF-8 branch name preserved verbatim by `--short`.
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/utf8-sym", "refs/heads/äöü"],
            root,
        ),
        "set utf8 symref",
    );
    let out = run_libra_command(&["symbolic-ref", "--short", "refs/heads/utf8-sym"], root);
    assert_cli_success(&out, "--short utf8");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "äöü\n");
}

#[test]
fn sy10_short_remote_suffix() {
    // TC-3159: `refs/remotes/origin/HEAD` target shortens via `/HEAD` suffix rule to `origin`.
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/remote-head-sym",
                "refs/remotes/origin/HEAD",
            ],
            root,
        ),
        "set remote-head-sym",
    );
    let out = run_libra_command(
        &["symbolic-ref", "--short", "refs/heads/remote-head-sym"],
        root,
    );
    assert_cli_success(&out, "--short remote suffix");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "origin\n");
}

#[test]
fn sy10_short_almost_matching_prefix() {
    // TC-3160: `refs/headsXfoo` strips `refs/` -> `headsXfoo`.
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/almost", "refs/headsXfoo"],
            root,
        ),
        "set almost",
    );
    let out = run_libra_command(&["symbolic-ref", "--short", "refs/heads/almost"], root);
    assert_cli_success(&out, "--short almost matching prefix");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "headsXfoo\n");
}

#[test]
fn sy10_short_percent() {
    // TC-3161: `refs/heads/%foo` shortens cleanly to `%foo` without printf corruption.
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "refs/heads/pct", "refs/heads/%foo"], root),
        "set pct",
    );
    let out = run_libra_command(&["symbolic-ref", "--short", "refs/heads/pct"], root);
    assert_cli_success(&out, "--short percent");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "%foo\n");
}

#[test]
fn sy10_head_output_unchanged() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let full = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert_cli_success(&full, "HEAD full");
    assert_eq!(String::from_utf8_lossy(&full.stdout), "refs/heads/main\n");

    let short = run_libra_command(&["symbolic-ref", "--short", "HEAD"], root);
    assert_cli_success(&short, "HEAD short");
    assert_eq!(String::from_utf8_lossy(&short.stdout), "main\n");
}

// =========================================================================
// Issue #556 — SY-11: non-HEAD JSON success output
// =========================================================================

#[test]
fn sy11_json_read_fields() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Generic symbolic ref JSON read.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/json-alias", "refs/heads/main"],
            root,
        ),
        "seed generic",
    );
    let gen_out = run_libra_command(&["--json", "symbolic-ref", "refs/heads/json-alias"], root);
    assert_cli_success(&gen_out, "json read generic");
    let gen_json = parse_json_stdout(&gen_out);
    assert_eq!(gen_json["command"], "symbolic-ref");
    assert_eq!(gen_json["data"]["name"], "refs/heads/json-alias");
    assert_eq!(gen_json["data"]["target"], "refs/heads/main");
    assert_eq!(gen_json["data"]["short"], "main");
    assert_eq!(gen_json["data"]["action"], "read");

    // Remote HEAD JSON read.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "seed remote HEAD",
    );
    let rem_out = run_libra_command(
        &["--json", "symbolic-ref", "refs/remotes/origin/HEAD"],
        root,
    );
    assert_cli_success(&rem_out, "json read remote HEAD");
    let rem_json = parse_json_stdout(&rem_out);
    assert_eq!(rem_json["command"], "symbolic-ref");
    assert_eq!(rem_json["data"]["name"], "refs/remotes/origin/HEAD");
    assert_eq!(rem_json["data"]["target"], "refs/remotes/origin/main");
    assert_eq!(rem_json["data"]["short"], "origin/main");
    assert_eq!(rem_json["data"]["action"], "read");
}

#[test]
fn sy11_json_set_action() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Generic symbolic ref JSON set.
    let gen_set = run_libra_command(
        &[
            "--json",
            "symbolic-ref",
            "refs/heads/json-set",
            "refs/heads/main",
        ],
        root,
    );
    assert_cli_success(&gen_set, "json set generic");
    let gen_json = parse_json_stdout(&gen_set);
    assert_eq!(gen_json["command"], "symbolic-ref");
    assert_eq!(gen_json["data"]["name"], "refs/heads/json-set");
    assert_eq!(gen_json["data"]["target"], "refs/heads/main");
    assert_eq!(gen_json["data"]["short"], "main");
    assert_eq!(gen_json["data"]["action"], "set");

    // Remote HEAD JSON set.
    let rem_set = run_libra_command(
        &[
            "--json",
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/release",
        ],
        root,
    );
    assert_cli_success(&rem_set, "json set remote HEAD");
    let rem_json = parse_json_stdout(&rem_set);
    assert_eq!(rem_json["command"], "symbolic-ref");
    assert_eq!(rem_json["data"]["name"], "refs/remotes/origin/HEAD");
    assert_eq!(rem_json["data"]["target"], "refs/remotes/origin/release");
    assert_eq!(rem_json["data"]["short"], "origin/release");
    assert_eq!(rem_json["data"]["action"], "set");
}

#[test]
fn sy11_head_json_unchanged() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let out = run_libra_command(&["--json", "symbolic-ref", "HEAD"], root);
    assert_cli_success(&out, "json read HEAD");
    let json = parse_json_stdout(&out);
    assert_eq!(json["command"], "symbolic-ref");
    assert_eq!(json["data"]["name"], "HEAD");
    assert_eq!(json["data"]["target"], "refs/heads/main");
    assert_eq!(json["data"]["short"], "main");
    assert_eq!(json["data"]["action"], "read");
}

#[test]
fn rbt04_symbolic_ref_overwrites_direct_refs_atomically() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // 1. Direct local branch -> symbolic ref.
    assert_cli_success(
        &run_libra_command(&["branch", "direct-branch"], root),
        "create direct-branch",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/direct-branch",
                "refs/heads/main",
            ],
            root,
        ),
        "overwrite direct branch with symbolic ref",
    );
    let br_read = run_libra_command(&["symbolic-ref", "refs/heads/direct-branch"], root);
    assert_cli_success(&br_read, "read overwritten branch symref");
    assert_eq!(
        String::from_utf8_lossy(&br_read.stdout).trim(),
        "refs/heads/main"
    );
    // Deleting via symbolic-ref -d leaves NO leftover direct branch behind.
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "-d", "refs/heads/direct-branch"], root),
        "delete overwritten branch symref",
    );
    let br_missing = run_libra_command(&["show-ref", "--verify", "refs/heads/direct-branch"], root);
    assert!(
        !br_missing.status.success(),
        "direct branch must not reappear after deleting symbolic ref"
    );

    // 2. Direct tag -> symbolic ref.
    assert_cli_success(
        &run_libra_command(&["tag", "direct-tag", "HEAD"], root),
        "create direct-tag",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/tags/direct-tag", "refs/heads/main"],
            root,
        ),
        "overwrite direct tag with symbolic ref",
    );
    let tag_read = run_libra_command(&["symbolic-ref", "refs/tags/direct-tag"], root);
    assert_cli_success(&tag_read, "read overwritten tag symref");
    assert_eq!(
        String::from_utf8_lossy(&tag_read.stdout).trim(),
        "refs/heads/main"
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "-d", "refs/tags/direct-tag"], root),
        "delete overwritten tag symref",
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/tags/direct-tag"], root)
            .status
            .success(),
        "direct tag must not reappear after deleting symbolic ref"
    );

    // 3. Direct generic ref -> symbolic ref.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/odd/direct-generic", &head_oid], root),
        "create direct generic ref",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/odd/direct-generic", "refs/heads/main"],
            root,
        ),
        "overwrite direct generic ref with symbolic ref",
    );
    let gen_read = run_libra_command(&["symbolic-ref", "refs/odd/direct-generic"], root);
    assert_cli_success(&gen_read, "read overwritten generic symref");
    assert_eq!(
        String::from_utf8_lossy(&gen_read.stdout).trim(),
        "refs/heads/main"
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "-d", "refs/odd/direct-generic"], root),
        "delete overwritten generic symref",
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/odd/direct-generic"], root)
            .status
            .success(),
        "direct generic ref must not reappear after deleting symbolic ref"
    );

    // 4. Direct remote HEAD -> symbolic remote HEAD.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", &head_oid], root),
        "seed origin/main",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/HEAD", &head_oid], root),
        "seed direct origin/HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "overwrite direct remote HEAD with symbolic remote HEAD",
    );
    let rhead = run_libra_command(&["symbolic-ref", "refs/remotes/origin/HEAD"], root);
    assert_cli_success(&rhead, "read overwritten remote HEAD");
    assert_eq!(
        String::from_utf8_lossy(&rhead.stdout).trim(),
        "refs/remotes/origin/main"
    );
}

#[test]
fn rbt04_symbolic_ref_head_non_heads_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/foo", &head_oid], root),
        "create refs/foo",
    );
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", "HEAD", "refs/foo"], root),
        "symbolic-ref HEAD refs/foo",
    );
    let full = run_libra_command(&["symbolic-ref", "HEAD"], root);
    assert_cli_success(&full, "read HEAD -> refs/foo");
    assert_eq!(String::from_utf8_lossy(&full.stdout).trim(), "refs/foo");

    let short = run_libra_command(&["symbolic-ref", "--short", "HEAD"], root);
    assert_cli_success(&short, "read --short HEAD -> refs/foo");
    assert_eq!(String::from_utf8_lossy(&short.stdout).trim(), "foo");

    let no_rec = run_libra_command(&["symbolic-ref", "--no-recurse", "HEAD"], root);
    assert_cli_success(&no_rec, "read --no-recurse HEAD -> refs/foo");
    assert_eq!(String::from_utf8_lossy(&no_rec.stdout).trim(), "refs/foo");

    // Non-`refs/` target for HEAD is refused with exit 128.
    let bad_outside = run_libra_command(&["symbolic-ref", "HEAD", "foo"], root);
    assert_eq!(bad_outside.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&bad_outside.stderr)
            .contains("Refusing to point HEAD outside of refs/"),
        "stderr={}",
        String::from_utf8_lossy(&bad_outside.stderr)
    );

    // Invalid refname under `refs/` is refused with exit 128.
    let bad_name = run_libra_command(&["symbolic-ref", "HEAD", "refs/bad..name"], root);
    assert_eq!(bad_name.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&bad_name.stderr).contains("invalid ref"),
        "stderr={}",
        String::from_utf8_lossy(&bad_name.stderr)
    );
}
