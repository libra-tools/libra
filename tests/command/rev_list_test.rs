//! Integration tests for `rev-list` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use git_internal::hash::{HashKind, set_hash_kind_for_test};

use super::*;

fn create_two_commit_repo_with_direct_tip_update(timestamp_offset: usize) -> tempfile::TempDir {
    let _hash_guard = set_hash_kind_for_test(HashKind::Sha1);
    let repo = create_committed_repo_via_cli();
    let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    runtime.block_on(async {
        let _guard = ChangeDirGuard::new(repo.path());
        let parent_id = Head::current_commit().await.expect("expected HEAD commit");
        let parent: Commit = load_object(&parent_id).expect("failed to load parent commit");
        let mut author = parent.author.clone();
        let mut committer = parent.committer.clone();
        author.timestamp = parent.committer.timestamp + timestamp_offset;
        committer.timestamp = parent.committer.timestamp + timestamp_offset;
        let commit = Commit::new(author, committer, parent.tree_id, vec![parent_id], "second");
        save_object(&commit, &commit.id).expect("failed to save second commit");
        Branch::update_branch("main", &commit.id.to_string(), None)
            .await
            .expect("failed to update main branch");
    });

    repo
}

#[path = "rev_list_output_test.rs"]
mod rev_list_output_test;

#[path = "rev_list_parent_filter_test.rs"]
mod rev_list_parent_filter_test;

#[path = "rev_list_range_test.rs"]
mod rev_list_range_test;

#[path = "rev_list_date_filter_test.rs"]
mod rev_list_date_filter_test;

#[path = "rev_list_first_parent_test.rs"]
mod rev_list_first_parent_test;

#[path = "rev_list_author_filter_test.rs"]
mod rev_list_author_filter_test;
#[path = "rev_list_cherry_filter_test.rs"]
mod rev_list_cherry_filter_test;
#[path = "rev_list_cherry_shorthand_test.rs"]
mod rev_list_cherry_shorthand_test;
#[path = "rev_list_children_test.rs"]
mod rev_list_children_test;
#[path = "rev_list_committer_filter_test.rs"]
mod rev_list_committer_filter_test;
#[path = "rev_list_grep_filter_test.rs"]
mod rev_list_grep_filter_test;
#[path = "rev_list_path_filter_test.rs"]
mod rev_list_path_filter_test;
#[path = "rev_list_rl538_test.rs"]
mod rl538;

#[test]
fn test_rev_list_defaults_to_head() {
    let repo = create_committed_repo_via_cli();

    let implicit = run_libra_command(&["rev-list"], repo.path());
    assert_cli_success(&implicit, "rev-list");

    let explicit = run_libra_command(&["rev-list", "HEAD"], repo.path());
    assert_cli_success(&explicit, "rev-list HEAD");

    assert_eq!(implicit.stdout, explicit.stdout);
}

#[test]
fn test_rev_list_head_lists_reachable_commits_newest_first() {
    let repo = create_two_commit_repo_with_direct_tip_update(1);

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let parent = run_libra_command(&["rev-parse", "HEAD~1"], repo.path());
    assert_cli_success(&parent, "rev-parse HEAD~1");
    let parent_hash = String::from_utf8_lossy(&parent.stdout).trim().to_string();

    let output = run_libra_command(&["rev-list", "HEAD"], repo.path());
    assert_cli_success(&output, "rev-list HEAD");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout.lines().collect::<Vec<_>>();
    assert_eq!(lines, vec![head_hash.as_str(), parent_hash.as_str()]);
}

#[test]
fn test_rev_list_preserves_traversal_order_for_equal_timestamps() {
    let repo = create_two_commit_repo_with_direct_tip_update(0);

    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_hash = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let parent = run_libra_command(&["rev-parse", "HEAD~1"], repo.path());
    assert_cli_success(&parent, "rev-parse HEAD~1");
    let parent_hash = String::from_utf8_lossy(&parent.stdout).trim().to_string();

    let output = run_libra_command(&["rev-list", "HEAD"], repo.path());
    assert_cli_success(&output, "rev-list HEAD with equal timestamps");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = stdout.lines().collect::<Vec<_>>();
    assert_eq!(lines, vec![head_hash.as_str(), parent_hash.as_str()]);
}

#[test]
fn test_rev_list_supports_revision_navigation() {
    let repo = create_two_commit_repo_with_direct_tip_update(1);

    let parent = run_libra_command(&["rev-parse", "HEAD~1"], repo.path());
    assert_cli_success(&parent, "rev-parse HEAD~1");
    let parent_hash = String::from_utf8_lossy(&parent.stdout).trim().to_string();

    let output = run_libra_command(&["rev-list", "HEAD~1"], repo.path());
    assert_cli_success(&output, "rev-list HEAD~1");

    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), parent_hash);
}

#[test]
fn test_rev_list_max_count_and_skip_limit_visible_output() {
    let repo = create_two_commit_repo_with_direct_tip_update(1);

    let full = run_libra_command(&["rev-list", "HEAD"], repo.path());
    assert_cli_success(&full, "rev-list HEAD");
    let full_stdout = String::from_utf8_lossy(&full.stdout);
    let full_lines = full_stdout.lines().collect::<Vec<_>>();
    assert_eq!(full_lines.len(), 2, "expected two commits: {full_stdout}");

    let limited = run_libra_command(&["rev-list", "--max-count", "1", "HEAD"], repo.path());
    assert_cli_success(&limited, "rev-list --max-count 1 HEAD");
    let limited_stdout = String::from_utf8_lossy(&limited.stdout);
    assert_eq!(
        limited_stdout.lines().collect::<Vec<_>>(),
        vec![full_lines[0]]
    );

    let short_limited = run_libra_command(&["rev-list", "-n", "1", "HEAD"], repo.path());
    assert_cli_success(&short_limited, "rev-list -n 1 HEAD");
    assert_eq!(short_limited.stdout, limited.stdout);

    let skipped = run_libra_command(
        &["rev-list", "--skip", "1", "--max-count", "1", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&skipped, "rev-list --skip 1 --max-count 1 HEAD");
    let skipped_stdout = String::from_utf8_lossy(&skipped.stdout);
    assert_eq!(
        skipped_stdout.lines().collect::<Vec<_>>(),
        vec![full_lines[1]]
    );
}

#[test]
fn test_rev_list_count_reports_filtered_commit_count() {
    let repo = create_two_commit_repo_with_direct_tip_update(1);

    let all = run_libra_command(&["rev-list", "--count", "HEAD"], repo.path());
    assert_cli_success(&all, "rev-list --count HEAD");
    assert_eq!(String::from_utf8_lossy(&all.stdout).trim(), "2");

    let limited = run_libra_command(
        &[
            "rev-list",
            "--count",
            "--skip",
            "1",
            "--max-count",
            "1",
            "HEAD",
        ],
        repo.path(),
    );
    assert_cli_success(&limited, "rev-list --count --skip 1 --max-count 1 HEAD");
    assert_eq!(String::from_utf8_lossy(&limited.stdout).trim(), "1");
}

#[test]
fn test_rev_list_invalid_target_returns_cli_error_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["rev-list", "badref"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(
        stderr.contains(
            "ambiguous argument 'badref': unknown revision or path not in the working tree."
        ),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn test_rev_list_tag_to_tree_tip_lists_nothing() {
    let repo = create_committed_repo_via_cli();
    let tag_id = create_non_commit_tag_object(repo.path());

    let output = run_libra_command(&["rev-list", tag_id.as_str()], repo.path());
    assert_cli_success(&output, "rev-list <tag-pointing-to-tree>");
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout for non-commit tag tip without --objects, got: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rev_list_accepts_fully_qualified_remote_tracking_ref() {
    let repo = tempfile::tempdir().expect("failed to create repository root");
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

    let output = run_libra_command(&["rev-list", "refs/remotes/origin/main"], repo.path());
    assert_cli_success(&output, "rev-list refs/remotes/origin/main");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        head.to_string()
    );
}

#[test]
fn test_rev_list_reverse_outputs_oldest_first() {
    let repo = create_two_commit_repo_with_direct_tip_update(1);
    let p = repo.path();
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let parent = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], p).stdout)
        .trim()
        .to_string();

    // --reverse flips the default newest-first order to oldest-first.
    let out = run_libra_command(&["rev-list", "--reverse", "HEAD"], p);
    assert_cli_success(&out, "rev-list --reverse HEAD");
    let lines = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        vec![parent.clone(), head.clone()],
        "reverse = oldest first"
    );

    // Commit limiting is applied BEFORE the reverse: `-n 1` selects the newest
    // (head); reversing a single commit is still head. (Were it reverse-first,
    // the output would be the parent.)
    let out2 = run_libra_command(&["rev-list", "-n", "1", "--reverse", "HEAD"], p);
    assert_cli_success(&out2, "rev-list -n 1 --reverse HEAD");
    let lines2 = String::from_utf8_lossy(&out2.stdout)
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        lines2,
        vec![head.clone()],
        "limit-then-reverse keeps the newest"
    );
}

#[test]
fn test_rev_list_all_includes_every_ref() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let c1 = rev("HEAD");

    // A divergent commit on branch `other`.
    assert_cli_success(&run_libra_command(&["branch", "other"], p), "branch other");
    assert_cli_success(&run_libra_command(&["switch", "other"], p), "switch other");
    std::fs::write(p.join("other.txt"), "o\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "other.txt"], p), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = rev("HEAD");

    // Advance main with its own commit.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("main.txt"), "m\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "commit c3",
    );
    let c3 = rev("HEAD");

    // `rev-list main` sees main's history but not the `other` branch tip.
    let main_only = run_libra_command(&["rev-list", "main"], p);
    assert_cli_success(&main_only, "rev-list main");
    let s = String::from_utf8_lossy(&main_only.stdout).into_owned();
    assert!(s.contains(&c3) && s.contains(&c1), "main has c3+c1: {s:?}");
    assert!(!s.contains(&c2), "main must not see other's c2: {s:?}");

    // `rev-list --all` includes every ref tip's history.
    let all = run_libra_command(&["rev-list", "--all"], p);
    assert_cli_success(&all, "rev-list --all");
    let s_all = String::from_utf8_lossy(&all.stdout).into_owned();
    assert!(
        s_all.contains(&c1) && s_all.contains(&c2) && s_all.contains(&c3),
        "--all must include c1, c2 (other), and c3 (main): {s_all:?}"
    );
}

#[test]
fn test_rev_list_all_includes_tag_only_commits() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let c1 = rev("HEAD");

    // Commit c2 and tag it, then reset main back to c1 so c2 is reachable ONLY
    // via the tag (not from any branch).
    std::fs::write(p.join("t.txt"), "t\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t.txt"], p), "add t");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = rev("HEAD");
    assert_cli_success(&run_libra_command(&["tag", "mytag"], p), "tag mytag at c2");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &c1], p),
        "reset main to c1",
    );

    // main no longer reaches c2.
    let main_only = run_libra_command(&["rev-list", "main"], p);
    assert_cli_success(&main_only, "rev-list main");
    assert!(
        !String::from_utf8_lossy(&main_only.stdout).contains(&c2),
        "main must not reach the tag-only commit c2"
    );

    // --all reaches c2 through the tag (seeded by object id, not name).
    let all = run_libra_command(&["rev-list", "--all"], p);
    assert_cli_success(&all, "rev-list --all");
    let s = String::from_utf8_lossy(&all.stdout).into_owned();
    assert!(
        s.contains(&c1) && s.contains(&c2),
        "--all must include the tag-only commit c2: {s:?}"
    );
}

#[test]
fn test_rev_list_all_on_unborn_repo_is_empty() {
    // `--all` supplies the ref set as input; with no refs the output is empty
    // (exit 0), not a fallback to an unborn HEAD error.
    let repo = tempfile::tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let out = run_libra_command(&["rev-list", "--all"], repo.path());
    assert_cli_success(&out, "rev-list --all on an unborn repo");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "no refs -> empty output: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn test_rev_list_all_includes_detached_head_commit() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let c1 = rev("HEAD");

    // Detach HEAD, then make a commit reachable only from the detached HEAD.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &c1], p),
        "detach HEAD",
    );
    std::fs::write(p.join("d.txt"), "d\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "d.txt"], p), "add d");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "detached", "--no-verify"], p),
        "commit detached",
    );
    let cdet = rev("HEAD");
    assert_ne!(cdet, c1, "detached commit must advance HEAD");

    // main does not reach the detached commit.
    let main_only = run_libra_command(&["rev-list", "main"], p);
    assert_cli_success(&main_only, "rev-list main");
    assert!(
        !String::from_utf8_lossy(&main_only.stdout).contains(&cdet),
        "main must not reach the detached commit"
    );

    // --all includes the detached HEAD commit (Git seeds --all with HEAD too).
    let all = run_libra_command(&["rev-list", "--all"], p);
    assert_cli_success(&all, "rev-list --all");
    assert!(
        String::from_utf8_lossy(&all.stdout).contains(&cdet),
        "--all must include the detached HEAD commit: {}",
        String::from_utf8_lossy(&all.stdout)
    );
}

#[test]
fn test_rev_list_date_order_matches_default_ordering() {
    let repo = create_two_commit_repo_with_direct_tip_update(1);
    let p = repo.path();
    // --date-order is accepted and produces Libra's default committer-date
    // (newest-first) ordering.
    let default = run_libra_command(&["rev-list", "HEAD"], p);
    assert_cli_success(&default, "rev-list HEAD");
    let dated = run_libra_command(&["rev-list", "--date-order", "HEAD"], p);
    assert_cli_success(&dated, "rev-list --date-order HEAD");
    assert_eq!(
        String::from_utf8_lossy(&default.stdout),
        String::from_utf8_lossy(&dated.stdout),
        "--date-order matches the default ordering"
    );
}

#[test]
fn test_rev_list_boundary() {
    // `--boundary <range>` lists the included commits, then the excluded frontier
    // commits (parents of an included commit that fall in the excluded set) each
    // prefixed with `-`, after the listed commits. Matches git rev-list --boundary.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for i in 1..=4 {
        std::fs::write(p.join("f.txt"), format!("{i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("c{i}"), "--no-verify"], p),
            "commit",
        );
    }
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let head = rev("HEAD");
    let h1 = rev("HEAD~1");
    let boundary_commit = rev("HEAD~2"); // parent of HEAD~1, excluded by the range

    let out = run_libra_command(&["rev-list", "--boundary", "HEAD~2..HEAD"], p);
    assert_cli_success(&out, "rev-list --boundary HEAD~2..HEAD");
    let lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.to_string())
        .collect();

    // Included commits (HEAD, HEAD~1) are listed plain; the boundary is prefixed `-`.
    assert!(lines.contains(&head), "HEAD is listed: {lines:?}");
    assert!(lines.contains(&h1), "HEAD~1 is listed: {lines:?}");
    assert!(
        lines.contains(&format!("-{boundary_commit}")),
        "the excluded parent HEAD~2 is listed as a boundary commit (prefixed -): {lines:?}"
    );
    // The boundary line comes after the included commits and carries no plain entry.
    assert!(
        !lines.contains(&boundary_commit),
        "the boundary commit is not also listed unprefixed: {lines:?}"
    );

    // Without an exclusion there is no boundary.
    let no_range = run_libra_command(&["rev-list", "--boundary", "HEAD"], p);
    assert_cli_success(&no_range, "rev-list --boundary HEAD");
    assert!(
        !String::from_utf8_lossy(&no_range.stdout)
            .lines()
            .any(|l| l.starts_with('-')),
        "no boundary commits without an exclusion"
    );

    // `--count` includes the boundary commits (matching git): 2 listed + 1 boundary.
    let count = run_libra_command(&["rev-list", "--count", "--boundary", "HEAD~2..HEAD"], p);
    assert_cli_success(&count, "rev-list --count --boundary");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "3",
        "count includes the boundary commit (2 listed + 1 boundary)"
    );
    // Without --boundary the count is the interesting commits only.
    let plain_count = run_libra_command(&["rev-list", "--count", "HEAD~2..HEAD"], p);
    assert_eq!(String::from_utf8_lossy(&plain_count.stdout).trim(), "2");

    // `--max-count` cuts the walk: the boundary is the parent of the LAST listed
    // commit (HEAD~1), not the range start — matching git's "parents of returned
    // commits not themselves returned" rule.
    let limited = run_libra_command(
        &["rev-list", "--boundary", "--max-count=1", "HEAD~2..HEAD"],
        p,
    );
    assert_cli_success(&limited, "rev-list --boundary --max-count=1");
    let limited_lines: Vec<String> = String::from_utf8_lossy(&limited.stdout)
        .lines()
        .map(|l| l.to_string())
        .collect();
    assert!(
        limited_lines.contains(&head),
        "HEAD listed: {limited_lines:?}"
    );
    assert!(
        limited_lines.contains(&format!("-{h1}")),
        "boundary is the cut-point parent HEAD~1, not the range start: {limited_lines:?}"
    );
    assert!(
        !limited_lines
            .iter()
            .any(|l| l == &format!("-{boundary_commit}")),
        "the range start HEAD~2 is not the boundary under --max-count: {limited_lines:?}"
    );

    // Boundary commits flow through the same formatter: `--timestamp` prefixes the
    // boundary line with its committer timestamp before the `-`-marked id.
    let ts = run_libra_command(
        &["rev-list", "--boundary", "--timestamp", "HEAD~2..HEAD"],
        p,
    );
    assert_cli_success(&ts, "rev-list --boundary --timestamp");
    assert!(
        String::from_utf8_lossy(&ts.stdout).lines().any(|l| l
            .ends_with(&format!(" -{boundary_commit}"))
            && l.starts_with(char::is_numeric)),
        "boundary carries the committer timestamp before the -id: {}",
        String::from_utf8_lossy(&ts.stdout)
    );

    // `--reverse` reverses the COMPLETE stream (listed ++ boundary), so the boundary
    // row leads — matching git rev-list --reverse --boundary.
    let reversed = run_libra_command(&["rev-list", "--reverse", "--boundary", "HEAD~2..HEAD"], p);
    assert_cli_success(&reversed, "rev-list --reverse --boundary");
    let reversed_lines: Vec<String> = String::from_utf8_lossy(&reversed.stdout)
        .lines()
        .map(|l| l.to_string())
        .collect();
    assert_eq!(
        reversed_lines.first().map(String::as_str),
        Some(format!("-{boundary_commit}").as_str()),
        "the boundary row leads under --reverse: {reversed_lines:?}"
    );
    assert_eq!(
        reversed_lines.last().map(String::as_str),
        Some(head.as_str()),
        "HEAD is emitted last under --reverse: {reversed_lines:?}"
    );

    // `--children`: the boundary commit carries its children (the listed commits that
    // name it as a parent), even though it is itself excluded from the output set.
    let children = run_libra_command(&["rev-list", "--boundary", "--children", "HEAD~2..HEAD"], p);
    assert_cli_success(&children, "rev-list --boundary --children");
    assert!(
        String::from_utf8_lossy(&children.stdout)
            .lines()
            .any(|l| l == format!("-{boundary_commit} {h1}")),
        "boundary row lists its child HEAD~1: {}",
        String::from_utf8_lossy(&children.stdout)
    );
}

#[test]
fn test_rev_list_boundary_merge_metadata() {
    // Boundary behavior on a merge range, matching git:
    //  - `--first-parent --boundary --parents` rewrites away the parents of the
    //    un-walked second-parent boundary (bare `-id`), while the first-parent-chain
    //    boundary keeps its real parent.
    //  - `--boundary --children` surfaces a boundary commit's children even though it
    //    is itself excluded from the output.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let rev = |spec: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", spec], p).stdout)
            .trim()
            .to_string()
    };
    let run = |args: &[&str], ctx: &str| {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, ctx);
    };

    // c1 -> c2 on main; feat branches at c1 with f1; merge feat into main => m.
    std::fs::write(p.join("f.txt"), "1\n").unwrap();
    run(&["add", "f.txt"], "add c1");
    run(&["commit", "-m", "c1", "--no-verify"], "commit c1");
    let c1 = rev("HEAD");
    std::fs::write(p.join("f.txt"), "2\n").unwrap();
    run(&["add", "f.txt"], "add c2");
    run(&["commit", "-m", "c2", "--no-verify"], "commit c2");
    let c2 = rev("HEAD");
    run(&["branch", "feat", &c1], "branch feat");
    run(&["switch", "feat"], "switch feat");
    std::fs::write(p.join("g.txt"), "f\n").unwrap();
    run(&["add", "g.txt"], "add f1");
    run(&["commit", "-m", "f1", "--no-verify"], "commit f1");
    let f1 = rev("HEAD");
    // Return to the default branch and merge feat (creating a merge commit).
    let default_branch = if run_libra_command(&["switch", "main"], p).status.success() {
        "main"
    } else {
        run(&["switch", "master"], "switch master");
        "master"
    };
    let _ = default_branch;
    run(&["merge", "feat", "--no-edit"], "merge feat");
    let m = rev("HEAD");
    // Only proceed if a real merge commit formed (two parents).
    let parents = run_libra_command(&["rev-list", "--parents", "--max-count=1", &m], p);
    let parent_line = String::from_utf8_lossy(&parents.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    assert!(
        parent_line.contains(&c2) && parent_line.contains(&f1),
        "merge commit should have c2 and f1 as parents: {parent_line}"
    );

    // `--first-parent --boundary --parents c2..m`: f1 is an un-walked second parent →
    // its boundary row is bare; c2 is the first-parent-chain boundary → shows c1.
    let fp = run_libra_command(
        &[
            "rev-list",
            "--first-parent",
            "--boundary",
            "--parents",
            &format!("{c2}..{m}"),
        ],
        p,
    );
    assert_cli_success(&fp, "first-parent boundary parents");
    let fp_lines: Vec<String> = String::from_utf8_lossy(&fp.stdout)
        .lines()
        .map(|l| l.to_string())
        .collect();
    assert!(
        fp_lines.iter().any(|l| l == &format!("-{f1}")),
        "un-walked second-parent boundary f1 is bare (no parents): {fp_lines:?}"
    );
    assert!(
        fp_lines.iter().any(|l| l == &format!("-{c2} {c1}")),
        "first-parent-chain boundary c2 keeps its real parent c1: {fp_lines:?}"
    );

    // `--boundary --children c2..m`: the boundary c2 surfaces its child m.
    let ch = run_libra_command(
        &[
            "rev-list",
            "--boundary",
            "--children",
            &format!("{c2}..{m}"),
        ],
        p,
    );
    assert_cli_success(&ch, "boundary children");
    assert!(
        String::from_utf8_lossy(&ch.stdout)
            .lines()
            .any(|l| l.starts_with(&format!("-{c2}")) && l.contains(&m)),
        "boundary c2 lists its child m: {}",
        String::from_utf8_lossy(&ch.stdout)
    );

    // Regression: `--reverse` must NOT reorder a boundary's child list — it only
    // reverses output ROWS. Using `c1..m`, the boundary `-c1` has two children
    // (c2 and f1). The `-c1 …` child line must be byte-identical with and without
    // `--reverse` (this fails if boundary children are computed after the reverse).
    let boundary_child_line = |reverse: bool| -> String {
        let mut argv = vec!["rev-list"];
        if reverse {
            argv.push("--reverse");
        }
        argv.extend_from_slice(&["--boundary", "--children"]);
        let range = format!("{c1}..{m}");
        argv.push(&range);
        let out = run_libra_command(&argv, p);
        assert_cli_success(&out, "boundary children child-order");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find(|l| l.starts_with(&format!("-{c1}")))
            .unwrap_or_default()
            .to_string()
    };
    let forward = boundary_child_line(false);
    let reversed = boundary_child_line(true);
    assert!(
        forward.contains(&c2) && forward.contains(&f1),
        "boundary c1 lists both children: {forward}"
    );
    assert_eq!(
        forward, reversed,
        "the boundary child list is identical with and without --reverse (only rows reverse)"
    );
}

/// `rev-list --objects HEAD` lists the commit, then the deduplicated reachable
/// tree/blob objects: the root tree as `<oid> ` (empty path, trailing space) and
/// each blob as `<oid> <path>`. Matches `git rev-list --objects` formatting.
#[test]
fn test_rev_list_objects_lists_tree_and_blobs() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["rev-list", "--objects", "HEAD"], repo.path());
    assert_cli_success(&out, "rev-list --objects HEAD");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();

    // First line is the commit oid with NO trailing space / path.
    assert!(
        !lines[0].contains(' ') && lines[0].len() == 40,
        "first line is the bare commit oid: {:?}",
        lines[0]
    );

    // The root tree line is `<oid> ` — 40-hex oid, a space, then an empty path.
    assert!(
        lines.iter().any(|l| {
            l.len() == 41 && l.ends_with(' ') && l[..40].chars().all(|c| c.is_ascii_hexdigit())
        }),
        "root tree printed as `<oid> ` with empty path: {lines:?}"
    );

    // The committed file appears as a blob line `<oid> tracked.txt`.
    assert!(
        lines.iter().any(|l| l.ends_with(" tracked.txt")),
        "tracked.txt blob is listed with its path: {lines:?}"
    );

    // Object ids are deduplicated (no oid repeated across object lines).
    let object_oids: Vec<&str> = lines[1..].iter().map(|l| &l[..40]).collect();
    let mut sorted = object_oids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        object_oids.len(),
        "object ids are deduplicated: {object_oids:?}"
    );
}

/// `rev-list --json --objects` carries the objects in a structured `objects`
/// array of `{ oid, path }`; the array is omitted when `--objects` is not given.
#[test]
fn test_rev_list_objects_json_contract() {
    let repo = create_committed_repo_via_cli();

    let with = run_libra_command(&["--json", "rev-list", "--objects", "HEAD"], repo.path());
    assert_cli_success(&with, "rev-list --json --objects");
    let json: serde_json::Value = serde_json::from_slice(&with.stdout).expect("valid JSON");
    let objects = json["data"]["objects"].as_array().expect("objects array");
    assert!(
        objects.iter().any(|o| o["path"] == "tracked.txt"),
        "objects array names tracked.txt: {json}"
    );
    assert!(
        objects
            .iter()
            .any(|o| o["path"] == "" && o["oid"].as_str().is_some_and(|s| s.len() == 40)),
        "objects array includes the root tree with an empty path: {json}"
    );

    // Without --objects the field is omitted.
    let without = run_libra_command(&["--json", "rev-list", "HEAD"], repo.path());
    assert_cli_success(&without, "rev-list --json");
    let json: serde_json::Value = serde_json::from_slice(&without.stdout).expect("valid JSON");
    assert!(
        json["data"].get("objects").is_none(),
        "objects omitted without --objects: {json}"
    );
}

/// `--objects-edge` implies `--objects` and additionally prints the excluded
/// boundary commit(s) with a `-` prefix (edge markers for pack builders).
#[test]
fn test_rev_list_objects_edge_marks_boundary() {
    let repo = create_committed_repo_via_cli();
    // Add a second commit so HEAD~1 is an excludable boundary.
    std::fs::write(repo.path().join("more.txt"), "more\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "more.txt"], repo.path()),
        "add more.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], repo.path()),
        "second commit",
    );

    let out = run_libra_command(&["rev-list", "--objects-edge", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&out, "rev-list --objects-edge HEAD~1..HEAD");
    let stdout = String::from_utf8(out.stdout).unwrap();
    // The excluded boundary commit (HEAD~1) is printed with a `-` prefix, and the
    // objects of the included commit are still listed (--objects implied).
    assert!(
        stdout.lines().any(|l| l.starts_with('-') && l.len() == 41),
        "boundary edge commit printed with `-` prefix: {stdout}"
    );
    assert!(
        stdout.lines().any(|l| l.ends_with(" more.txt")),
        "objects of the included commit are listed: {stdout}"
    );
}

/// `rev-list --objects A..B` emits only objects new to the included side: trees
/// and blobs shared with the excluded commit `A` are pre-marked uninteresting and
/// omitted (Git's object-closure semantics).
#[test]
fn test_rev_list_objects_excludes_unchanged_from_range() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join("docs")).unwrap();
    std::fs::write(p.join("src/main.rs"), "a\n").unwrap();
    std::fs::write(p.join("docs/readme.md"), "doc\n").unwrap();
    std::fs::write(p.join("top.txt"), "t\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    std::fs::write(p.join("src/main.rs"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "src/main.rs"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    let out = run_libra_command(&["rev-list", "--objects", "HEAD~1..HEAD"], p);
    assert_cli_success(&out, "rev-list --objects HEAD~1..HEAD");
    let stdout = String::from_utf8(out.stdout).unwrap();
    // Only the changed src subtree + blob appear; unchanged docs/top.txt/lib do not.
    assert!(
        stdout.contains(" src/main.rs"),
        "changed blob listed: {stdout}"
    );
    assert!(
        stdout.contains(" src\n"),
        "changed subtree listed: {stdout}"
    );
    assert!(
        !stdout.contains(" docs") && !stdout.contains(" top.txt"),
        "objects shared with the excluded commit are omitted: {stdout}"
    );
}

/// `rev-list --objects HEAD -- <pathspec>` prunes the object walk: only the root
/// tree, the matched subtree, and its contents are listed; unrelated subtrees and
/// blobs are dropped.
#[test]
fn test_rev_list_objects_pathspec_prunes_walk() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::create_dir_all(p.join("docs")).unwrap();
    std::fs::write(p.join("src/main.rs"), "a\n").unwrap();
    std::fs::write(p.join("docs/readme.md"), "doc\n").unwrap();
    std::fs::write(p.join("top.txt"), "t\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );

    let out = run_libra_command(&["rev-list", "--objects", "HEAD", "--", "src"], p);
    assert_cli_success(&out, "rev-list --objects HEAD -- src");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(" src/main.rs"),
        "matched blob listed: {stdout}"
    );
    assert!(
        stdout.contains(" src\n"),
        "matched subtree listed: {stdout}"
    );
    assert!(
        !stdout.contains("docs") && !stdout.contains("top.txt"),
        "unrelated subtrees/blobs are pruned by the pathspec: {stdout}"
    );
}

/// `--count --objects` includes the enumerated objects in the count, so it equals
/// the number of lines `--objects` would print (commits + objects).
#[test]
fn test_rev_list_count_objects_includes_objects() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let listed = run_libra_command(&["rev-list", "--objects", "HEAD"], p);
    assert_cli_success(&listed, "rev-list --objects");
    let line_count = String::from_utf8(listed.stdout).unwrap().lines().count();

    let counted = run_libra_command(&["rev-list", "--count", "--objects", "HEAD"], p);
    assert_cli_success(&counted, "rev-list --count --objects");
    let count: usize = String::from_utf8(counted.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("count is a number");
    assert_eq!(
        count, line_count,
        "--count --objects counts commits + objects"
    );
}

/// `rev-list --objects` skips gitlink (`160000`/`TreeItemMode::Commit`) tree
/// entries — Git omits submodule pointers from object enumeration — while still
/// listing the sibling blob.
#[test]
#[serial(hash_kind)]
fn test_rev_list_objects_skips_gitlinks() {
    use git_internal::internal::object::{
        ObjectTrait,
        commit::Commit,
        signature::{Signature, SignatureType},
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    };
    use libra::utils::client_storage::ClientStorage;

    let repo = tempfile::tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let _kind = set_hash_kind_for_test(HashKind::Sha1);
    let storage = ClientStorage::try_init(repo.path().join(".libra/objects")).expect("storage");

    let blob_oid = ObjectHash::from_bytes(&[0x11; 20]).unwrap();
    let gitlink_oid = ObjectHash::from_bytes(&[0x22; 20]).unwrap();
    let tree = Tree::from_tree_items(vec![
        TreeItem {
            mode: TreeItemMode::Blob,
            id: blob_oid,
            name: "file.txt".to_string(),
        },
        TreeItem {
            mode: TreeItemMode::Commit,
            id: gitlink_oid,
            name: "submodule".to_string(),
        },
    ])
    .expect("build tree");
    // PM-03: the default `--missing=error` requires the blob to exist, so store
    // it (the gitlink pointer itself is still deliberately absent).
    storage.put(&blob_oid, b"x", ObjectType::Blob).unwrap();
    storage
        .put(&tree.id, &tree.to_data().unwrap(), ObjectType::Tree)
        .unwrap();
    let sig = Signature {
        signature_type: SignatureType::Author,
        name: "t".to_string(),
        email: "t@t".to_string(),
        timestamp: 1_700_000_000,
        timezone: "+0000".to_string(),
    };
    let mut committer = sig.clone();
    committer.signature_type = SignatureType::Committer;
    let commit = Commit::new(sig, committer, tree.id, vec![], "gitlink fixture");
    storage
        .put(&commit.id, &commit.to_data().unwrap(), ObjectType::Commit)
        .unwrap();

    let out = run_libra_command(
        &["rev-list", "--objects", &commit.id.to_string()],
        repo.path(),
    );
    assert_cli_success(&out, "rev-list --objects on a tree with a gitlink");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        {
            let needle = blob_oid.to_string();
            stdout.contains(&needle)
        },
        "the sibling blob is listed: {stdout}"
    );
    assert!(
        !{
            let needle = gitlink_oid.to_string();
            stdout.contains(&needle)
        },
        "the gitlink/submodule pointer is omitted: {stdout}"
    );
}

/// `rev-list --objects` fails (does not silently truncate) when an included
/// commit's tree references a subtree that is missing/corrupt — an
/// object-enumeration plumbing command must not emit an incomplete closure.
#[test]
#[serial(hash_kind)]
fn test_rev_list_objects_errors_on_corrupt_subtree() {
    use git_internal::internal::object::{
        ObjectTrait,
        commit::Commit,
        signature::{Signature, SignatureType},
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    };
    use libra::utils::client_storage::ClientStorage;

    let repo = tempfile::tempdir().unwrap();
    init_repo_via_cli(repo.path());
    let _kind = set_hash_kind_for_test(HashKind::Sha1);
    let storage = ClientStorage::try_init(repo.path().join(".libra/objects")).expect("storage");

    // Root tree points at a subtree that is never stored.
    let missing_subtree = ObjectHash::from_bytes(&[0x33; 20]).unwrap();
    let tree = Tree::from_tree_items(vec![TreeItem {
        mode: TreeItemMode::Tree,
        id: missing_subtree,
        name: "sub".to_string(),
    }])
    .expect("build tree");
    storage
        .put(&tree.id, &tree.to_data().unwrap(), ObjectType::Tree)
        .unwrap();
    let sig = Signature {
        signature_type: SignatureType::Author,
        name: "t".to_string(),
        email: "t@t".to_string(),
        timestamp: 1_700_000_000,
        timezone: "+0000".to_string(),
    };
    let mut committer = sig.clone();
    committer.signature_type = SignatureType::Committer;
    let commit = Commit::new(sig, committer, tree.id, vec![], "corrupt fixture");
    storage
        .put(&commit.id, &commit.to_data().unwrap(), ObjectType::Commit)
        .unwrap();

    let out = run_libra_command(
        &["rev-list", "--objects", &commit.id.to_string()],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "rev-list --objects must fail on a missing subtree rather than truncate"
    );
}

/// A parent omitted by `--max-count`/`-n` is NOT "excluded" — its shared objects
/// must still be listed. (Regression: `--objects -n 1 HEAD` lists HEAD's full
/// object closure, not just objects new since its parent.)
#[test]
fn test_rev_list_objects_n1_does_not_suppress_parent_objects() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("keep.txt"), "keep\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "keep.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    std::fs::write(p.join("new.txt"), "new\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    let out = run_libra_command(&["rev-list", "-n", "1", "--objects", "HEAD"], p);
    assert_cli_success(&out, "rev-list -n 1 --objects HEAD");
    let stdout = String::from_utf8(out.stdout).unwrap();
    // keep.txt is unchanged since the (omitted-by -n1, not excluded) parent, yet
    // it MUST still be listed — only `^`/range exclusions suppress objects.
    assert!(
        stdout.contains(" keep.txt"),
        "parent-shared blob still listed: {stdout}"
    );
    assert!(stdout.contains(" new.txt"), "new blob listed: {stdout}");
}

/// Regression: with a subtree object shared by two paths and mixed narrow/broad
/// pathspecs, the broad path must still contribute its objects. Dedup of emitted
/// objects must not prune a later, broader traversal of the same tree.
#[test]
fn test_rev_list_objects_shared_subtree_mixed_pathspecs() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    // a/ and b/ are byte-identical directories (so they share one tree object),
    // but x and y differ (two distinct blobs).
    std::fs::create_dir_all(p.join("a")).unwrap();
    std::fs::create_dir_all(p.join("b")).unwrap();
    std::fs::write(p.join("a/x"), "XXX").unwrap();
    std::fs::write(p.join("a/y"), "YYY").unwrap();
    std::fs::write(p.join("b/x"), "XXX").unwrap();
    std::fs::write(p.join("b/y"), "YYY").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );

    // Narrow `a/x` + broad `b`: a/x and b/y are distinct blobs and BOTH must be
    // listed (the broad `b` traversal must not be pruned by the narrow `a/x` one).
    let out = run_libra_command(&["rev-list", "--objects", "HEAD", "--", "a/x", "b"], p);
    assert_cli_success(&out, "rev-list --objects HEAD -- a/x b");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(" a/x"),
        "narrow pathspec blob listed: {stdout}"
    );
    assert!(
        stdout.contains(" b/y"),
        "broad pathspec's distinct blob is NOT dropped by shared-subtree dedup: {stdout}"
    );
}

/// `--count --objects` cannot be combined with the marked count modes
/// (`--left-right`/`--cherry-mark`/`--cherry`), since objects carry no side; the
/// combination is rejected rather than reporting an inflated first count field.
#[test]
fn test_rev_list_count_objects_rejects_marked_modes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for marked in [["--left-right"], ["--cherry-mark"], ["--cherry"]] {
        let mut argv = vec!["rev-list", "--count", "--objects"];
        argv.extend_from_slice(&marked);
        argv.push("HEAD");
        let out = run_libra_command(&argv, p);
        assert!(
            !out.status.success(),
            "--count --objects {marked:?} must be rejected: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// `--count --objects-edge` counts commits + objects but NOT the `-`-prefixed
/// edge commits (which are computed only as pack-builder edge markers, not a
/// user `--boundary`). The count therefore equals the plain `--objects` line
/// count, while `--objects-edge` itself prints the extra edge line.
#[test]
fn test_rev_list_count_objects_edge_excludes_edge_commits() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    std::fs::write(p.join("b.txt"), "b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    let object_lines =
        String::from_utf8(run_libra_command(&["rev-list", "--objects", "HEAD~1..HEAD"], p).stdout)
            .unwrap()
            .lines()
            .count();
    let edge_count: usize = String::from_utf8(
        run_libra_command(
            &["rev-list", "--count", "--objects-edge", "HEAD~1..HEAD"],
            p,
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .parse()
    .expect("count is numeric");
    assert_eq!(
        edge_count, object_lines,
        "--count --objects-edge counts commits + objects, not the edge commits"
    );
}

fn two_commit_shallow_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("second.txt"), "second\n").expect("write second");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    let log = run_libra_command(&["log", "--pretty=%H"], repo.path());
    assert_cli_success(&log, "log hashes");
    let child = String::from_utf8_lossy(&log.stdout)
        .lines()
        .next()
        .expect("HEAD")
        .trim()
        .to_string();
    let parent = String::from_utf8_lossy(&log.stdout)
        .lines()
        .nth(1)
        .expect("parent")
        .trim()
        .to_string();
    std::fs::remove_file(loose_object_path(repo.path(), &parent)).expect("delete parent");
    std::fs::write(
        repo.path().join(".libra").join("shallow"),
        format!("{child}\n"),
    )
    .expect("write shallow");
    repo
}

/// M-WALK W2: rev-list counts only the shallow-reachable history.
#[test]
fn test_rev_list_counts_shallow_history() {
    let repo = two_commit_shallow_repo();
    for args in [
        &["rev-list", "--count", "HEAD"][..],
        &["rev-list", "--all", "--count"][..],
    ] {
        let output = run_libra_command(args, repo.path());
        assert_cli_success(&output, &args.join(" "));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "1",
            "{args:?} must count only the boundary commit"
        );
    }
}

// --- BRL-04: date-priority walker with max-count early stop (G1–G10) ---

fn brl04_fresh_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    repo
}

fn brl04_commit_at(
    repo: &std::path::Path,
    path: &str,
    body: &str,
    message: &str,
    committer: u64,
    author: u64,
) {
    std::fs::write(repo.join(path), body).expect("write file");
    assert_cli_success(&run_libra_command(&["add", path], repo), "add");
    let committer_date = format!("{committer} +0000");
    let author_date = format!("{author} +0000");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", message, "--no-verify"],
            repo,
            &[
                ("GIT_COMMITTER_DATE", committer_date.as_str()),
                ("GIT_AUTHOR_DATE", author_date.as_str()),
            ],
        ),
        "commit",
    );
}

fn brl04_rev_list_count(repo: &std::path::Path, specs: &[&str]) -> u64 {
    let mut args = vec!["rev-list", "--count"];
    args.extend_from_slice(specs);
    let output = run_libra_command(&args, repo);
    assert_cli_success(&output, "rev-list --count");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("rev-list count")
}

fn brl04_with_load_count(repo: &std::path::Path, args: &[&str]) -> (std::process::Output, u64) {
    let loaded_path = repo.join(".commits-loaded");
    let _ = std::fs::remove_file(&loaded_path);
    let output = run_libra_command_with_env(
        args,
        repo,
        &[(
            "LIBRA_TEST_LOG_COMMITS_LOADED_PATH",
            loaded_path.to_str().expect("loaded path"),
        )],
    );
    assert_cli_success(&output, &args.join(" "));
    let loaded = std::fs::read_to_string(&loaded_path)
        .expect("load counter")
        .trim()
        .parse()
        .expect("load counter integer");
    (output, loaded)
}

fn brl04_lines(repo: &std::path::Path, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["rev-list"];
    args.extend_from_slice(extra);
    let output = run_libra_command(&args, repo);
    assert_cli_success(&output, &args.join(" "));
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn brl04_linear_history(n: usize) -> tempfile::TempDir {
    let repo = brl04_fresh_repo();
    for i in 1..=n {
        brl04_commit_at(
            repo.path(),
            "f.txt",
            &format!("v{i}\n"),
            &format!("m{i}"),
            1_900_000_000 + i as u64,
            1_900_000_000 + i as u64,
        );
    }
    assert_eq!(brl04_rev_list_count(repo.path(), &["HEAD"]), n as u64);
    repo
}

/// Clock-skewed history from ADR-BRL-02: M(10), P2(9), P1(5), B(5), A(5).
fn brl04_skew_repo() -> tempfile::TempDir {
    let repo = brl04_fresh_repo();
    brl04_commit_at(
        repo.path(),
        "a.txt",
        "a\n",
        "A",
        1_920_000_005,
        1_920_000_005,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "side"], repo.path()),
        "orphan side",
    );
    brl04_commit_at(
        repo.path(),
        "b.txt",
        "b\n",
        "B",
        1_920_000_005,
        1_920_000_005,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );
    brl04_commit_at(
        repo.path(),
        "p1.txt",
        "p1\n",
        "P1",
        1_920_000_005,
        1_920_000_005,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "side"], repo.path()),
        "switch side",
    );
    brl04_commit_at(
        repo.path(),
        "p2.txt",
        "p2\n",
        "P2",
        1_920_000_009,
        1_920_000_009,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main for merge",
    );
    let stamp = "1920000010 +0000";
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "merge",
                "side",
                "-m",
                "M",
                "--no-edit",
                "--no-verify",
                "--allow-unrelated-histories",
            ],
            repo.path(),
            &[("GIT_COMMITTER_DATE", stamp), ("GIT_AUTHOR_DATE", stamp)],
        ),
        "merge unrelated side",
    );
    repo
}

fn brl04_subjects_from_hashes(repo: &std::path::Path, hashes: &[String]) -> Vec<String> {
    hashes
        .iter()
        .map(|hash| {
            let output = run_libra_command(&["log", "-1", "--format=%s", hash], repo);
            assert_cli_success(&output, "subject for hash");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        })
        .collect()
}

/// Deep merges under a long non-merge tip chain: early-stop would miss merges.
fn brl04_merges_under_linear_tip() -> tempfile::TempDir {
    let repo = brl04_fresh_repo();
    brl04_commit_at(
        repo.path(),
        "base.txt",
        "base\n",
        "base",
        1_930_000_001,
        1_930_000_001,
    );
    for i in 1..=3 {
        let branch = format!("side{i}");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", &branch], repo.path()),
            "create side",
        );
        brl04_commit_at(
            repo.path(),
            &format!("s{i}.txt"),
            &format!("s{i}\n"),
            &format!("S{i}"),
            1_930_000_010 + i as u64,
            1_930_000_010 + i as u64,
        );
        assert_cli_success(
            &run_libra_command(&["switch", "main"], repo.path()),
            "back main",
        );
        // Diverging commit on main so the merge is not a fast-forward.
        brl04_commit_at(
            repo.path(),
            &format!("m{i}.txt"),
            &format!("m{i}\n"),
            &format!("Main{i}"),
            1_930_000_015 + i as u64,
            1_930_000_015 + i as u64,
        );
        let stamp = format!("{} +0000", 1_930_000_020 + i);
        assert_cli_success(
            &run_libra_command_with_env(
                &[
                    "merge",
                    &branch,
                    "-m",
                    &format!("Merge{i}"),
                    "--no-edit",
                    "--no-verify",
                    "--no-ff",
                ],
                repo.path(),
                &[
                    ("GIT_COMMITTER_DATE", stamp.as_str()),
                    ("GIT_AUTHOR_DATE", stamp.as_str()),
                ],
            ),
            "merge side",
        );
    }
    // Ten non-merge commits on tip so -n 5 never reaches the merges if early-stopped.
    for i in 1..=10 {
        brl04_commit_at(
            repo.path(),
            "tip.txt",
            &format!("tip{i}\n"),
            &format!("tip{i}"),
            1_930_000_100 + i as u64,
            1_930_000_100 + i as u64,
        );
    }
    repo
}

#[test]
fn rev_list_max_count_loads_bounded_commits() {
    let repo = brl04_linear_history(8);
    let (_output, loaded) = brl04_with_load_count(repo.path(), &["rev-list", "-n", "1", "HEAD"]);
    assert_eq!(loaded, 2, "tip plus the parent enqueued on the frontier");
    assert!(loaded < brl04_rev_list_count(repo.path(), &["HEAD"]));
}

#[test]
fn rev_list_max_count_with_skip_loads_bounded_commits() {
    let repo = brl04_linear_history(8);
    let (_output, loaded) =
        brl04_with_load_count(repo.path(), &["rev-list", "-n", "3", "--skip", "2", "HEAD"]);
    assert_eq!(loaded, 6, "skip 2 + 3 yields, plus the next parent");
    assert_eq!(brl04_rev_list_count(repo.path(), &["HEAD"]), 8);
}

#[test]
fn rev_list_limited_output_is_prefix_of_unlimited() {
    let repo = brl04_linear_history(8);
    let full = brl04_lines(repo.path(), &["HEAD"]);
    assert_eq!(full.len(), 8);
    for n in [1usize, 5, full.len()] {
        let limited = brl04_lines(repo.path(), &["-n", &n.to_string(), "HEAD"]);
        assert_eq!(limited, full[..n]);
    }
    // Unlimited eligible path also uses the walker (date-order no-op).
    let dated = brl04_lines(repo.path(), &["--date-order", "HEAD"]);
    assert_eq!(dated, full);
}

#[test]
fn rev_list_clock_skew_uses_date_priority_order() {
    let repo = brl04_skew_repo();
    let hashes = brl04_lines(repo.path(), &["HEAD"]);
    assert_eq!(
        brl04_subjects_from_hashes(repo.path(), &hashes),
        vec!["M", "P2", "P1", "B", "A"]
    );
}

#[test]
fn rev_list_clock_skew_limited_is_prefix() {
    let repo = brl04_skew_repo();
    let full = brl04_lines(repo.path(), &["HEAD"]);
    for n in [1usize, 3] {
        let limited = brl04_lines(repo.path(), &["-n", &n.to_string(), "HEAD"]);
        assert_eq!(limited, full[..n]);
    }
}

#[test]
fn rev_list_first_parent_limited_is_prefix() {
    let repo = brl04_skew_repo();
    let full = brl04_lines(repo.path(), &["--first-parent", "HEAD"]);
    assert!(!full.is_empty());
    for n in [1usize, full.len().min(2)] {
        let limited = brl04_lines(
            repo.path(),
            &["--first-parent", "-n", &n.to_string(), "HEAD"],
        );
        assert_eq!(limited, full[..n]);
    }
}

#[test]
fn rev_list_json_machine_limited_is_prefix() {
    let repo = brl04_linear_history(6);
    let unlimited_json = run_libra_command(&["--json", "rev-list", "HEAD"], repo.path());
    assert_cli_success(&unlimited_json, "json rev-list");
    let all = parse_json_stdout(&unlimited_json)["data"]["commits"]
        .as_array()
        .expect("commits")
        .clone();
    let n = 2;
    let limited_json = run_libra_command(
        &["--json", "rev-list", "-n", &n.to_string(), "HEAD"],
        repo.path(),
    );
    assert_cli_success(&limited_json, "json rev-list -n");
    let limited_json_value = parse_json_stdout(&limited_json);
    let head = limited_json_value["data"]["commits"]
        .as_array()
        .expect("limited commits");
    assert_eq!(head.len(), n);
    assert_eq!(head.as_slice(), &all[..n]);

    let unlimited_machine = run_libra_command(&["--machine", "rev-list", "HEAD"], repo.path());
    assert_cli_success(&unlimited_machine, "machine rev-list");
    let all_m = parse_json_stdout(&unlimited_machine)["data"]["commits"]
        .as_array()
        .expect("commits")
        .clone();
    let limited_machine = run_libra_command(
        &["--machine", "rev-list", "-n", &n.to_string(), "HEAD"],
        repo.path(),
    );
    assert_cli_success(&limited_machine, "machine rev-list -n");
    let limited_machine_value = parse_json_stdout(&limited_machine);
    let head_m = limited_machine_value["data"]["commits"]
        .as_array()
        .expect("limited commits");
    assert_eq!(head_m.len(), n);
    assert_eq!(head_m.as_slice(), &all_m[..n]);
}

#[test]
fn rev_list_merges_filter_with_max_count_is_ineligible() {
    let repo = brl04_merges_under_linear_tip();
    let merge_total = brl04_lines(repo.path(), &["--merges", "HEAD"]).len();
    assert!(merge_total >= 3, "fixture needs several merges");

    // Filter-then-limit: deep merges still appear. Early-stop-then-filter would
    // yield an empty list because the tip chain is non-merge.
    let limited = brl04_lines(repo.path(), &["--merges", "-n", "2", "HEAD"]);
    assert_eq!(
        limited.len(),
        2,
        "must still find merges beyond the tip window"
    );

    // Table-driven: each filter-chain representative still returns results under -n
    // when matches exist deeper than an early-stop window.
    for args in [
        &["rev-list", "--no-merges", "-n", "5", "HEAD"][..],
        &["rev-list", "--min-parents", "1", "-n", "5", "HEAD"][..],
        &["rev-list", "--max-parents", "2", "-n", "5", "HEAD"][..],
        &["rev-list", "--no-min-parents", "-n", "5", "HEAD"][..],
        &["rev-list", "--no-max-parents", "-n", "5", "HEAD"][..],
        &["rev-list", "--author", "Test", "-n", "5", "HEAD"][..],
        &["rev-list", "--committer", "Test", "-n", "5", "HEAD"][..],
        &["rev-list", "--grep", "tip", "-n", "5", "HEAD"][..],
        &["rev-list", "--since", "2000-01-01", "-n", "5", "HEAD"][..],
        &["rev-list", "--until", "2099-01-01", "-n", "5", "HEAD"][..],
    ] {
        let output = run_libra_command(args, repo.path());
        assert_cli_success(&output, &args.join(" "));
        let lines = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        assert_eq!(lines, 5, "{args:?} must keep filter-then-limit semantics");
    }
}

#[test]
fn rev_list_objects_edge_flags_stay_on_full_path() {
    let repo = brl04_linear_history(4);
    for flag in ["--objects-edge", "--objects-edge-aggressive"] {
        let unlimited = run_libra_command(&["rev-list", flag, "HEAD"], repo.path());
        assert_cli_success(&unlimited, flag);
        let unlimited_text = String::from_utf8_lossy(&unlimited.stdout);
        assert!(
            unlimited_text.contains(' '),
            "{flag} must enumerate objects: {unlimited_text}"
        );

        let limited = run_libra_command(&["rev-list", flag, "-n", "1", "HEAD"], repo.path());
        assert_cli_success(&limited, &format!("{flag} -n 1"));
        let limited_text = String::from_utf8_lossy(&limited.stdout);
        // Full path: limit applies after collect; edge frontier from the cut still prints.
        let limited_lines: Vec<&str> = limited_text.lines().collect();
        assert!(
            limited_lines.iter().any(|line| line.starts_with('-')),
            "{flag} -n 1 must keep edge markers from the full-path frontier: {limited_text}"
        );
        assert!(
            limited_lines.iter().any(|line| line.contains(' ')),
            "{flag} -n 1 must still list objects: {limited_text}"
        );
    }
}

#[test]
fn rev_list_full_path_options_unchanged() {
    let repo = brl04_linear_history(5);
    let full_count = brl04_rev_list_count(repo.path(), &["HEAD"]);
    assert_eq!(full_count, 5);

    let counted = run_libra_command(&["rev-list", "--count", "-n", "2", "HEAD"], repo.path());
    assert_cli_success(&counted, "--count -n 2");
    assert_eq!(String::from_utf8_lossy(&counted.stdout).trim(), "2");

    let reversed = brl04_lines(repo.path(), &["--reverse", "-n", "2", "HEAD"]);
    let forward = brl04_lines(repo.path(), &["-n", "2", "HEAD"]);
    assert_eq!(
        reversed,
        forward.iter().rev().cloned().collect::<Vec<_>>(),
        "--reverse stays limit-then-reverse on the full path"
    );

    let all = run_libra_command(&["rev-list", "--all", "--count"], repo.path());
    assert_cli_success(&all, "--all --count");
    assert_eq!(
        String::from_utf8_lossy(&all.stdout)
            .trim()
            .parse::<u64>()
            .expect("count"),
        full_count
    );

    let boundary = run_libra_command(&["rev-list", "--boundary", "-n", "1", "HEAD"], repo.path());
    assert_cli_success(&boundary, "--boundary -n 1");
    let boundary_text = String::from_utf8_lossy(&boundary.stdout);
    assert!(
        boundary_text.lines().any(|line| line.starts_with('-')),
        "boundary marker retained: {boundary_text}"
    );

    // Pathspec stays on the full path and still filters.
    let path_limited = brl04_lines(repo.path(), &["HEAD", "--", "f.txt"]);
    assert_eq!(path_limited.len(), 5);

    // left-right needs a symmetric difference; create a second tip.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], repo.path()),
        "branch other",
    );
    brl04_commit_at(
        repo.path(),
        "other.txt",
        "o\n",
        "other",
        1_900_000_050,
        1_900_000_050,
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "back main",
    );
    let left_right = run_libra_command(
        &["rev-list", "--left-right", "-n", "1", "main...other"],
        repo.path(),
    );
    assert_cli_success(&left_right, "--left-right -n 1");
    let lr = String::from_utf8_lossy(&left_right.stdout);
    assert!(
        lr.starts_with('<') || lr.starts_with('>'),
        "left-right prefix retained: {lr}"
    );
}

/// LG-01 (M-GREP G9): `rev-list --grep` matches `log --grep` semantics.
#[test]
#[serial(cwd)]
fn test_rev_list_grep_matches_log_semantics() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for (file, message) in [
        ("a.txt", "init"),
        ("b.txt", "fooXbar"),
        ("c.txt", "c++ (fix)"),
        ("d.txt", "foo.bar aaa"),
    ] {
        fs::write(p.join(file), format!("{file}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", message, "--no-verify"], p),
            "commit",
        );
    }

    // BRE literal `c++ (fix)`: exactly the one matching commit.
    let rev = run_libra_command(&["rev-list", "--grep", "c++ (fix)", "HEAD"], p);
    assert_cli_success(&rev, "rev-list --grep");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).lines().count(), 1);

    // `-E a+` is ERE: every subject containing an `a` matches (the fixture's
    // initial `base` commit included).
    let ere = run_libra_command(&["rev-list", "-E", "--grep", "a+", "HEAD"], p);
    assert_cli_success(&ere, "rev-list -E --grep");
    assert_eq!(String::from_utf8_lossy(&ere.stdout).lines().count(), 3);

    // `-F foo.bar` is a fixed string: one commit.
    let fixed = run_libra_command(&["rev-list", "-F", "--grep", "foo.bar", "HEAD"], p);
    assert_cli_success(&fixed, "rev-list -F --grep");
    assert_eq!(String::from_utf8_lossy(&fixed.stdout).lines().count(), 1);

    // Invalid BRE is a 129 usage error.
    let invalid = run_libra_command(&["rev-list", "--grep", r"a\(", "HEAD"], p);
    assert_eq!(invalid.status.code(), Some(129));
}

/// PM-03: `--missing=<action>` on a repository with locally deleted objects.
#[test]
fn rev_list_missing_actions_on_local_missing_objects() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    run_libra_command(&["config", "set", "user.name", "t"], repo.path());
    run_libra_command(&["config", "set", "user.email", "t@t"], repo.path());
    std::fs::write(repo.path().join("one.t"), "one\n").expect("write one");
    std::fs::write(repo.path().join("two.t"), "two\n").expect("write two");
    assert_cli_success(
        &run_libra_command(&["add", "one.t", "two.t"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
        "commit",
    );
    let baseline = run_libra_command(&["rev-list", "--objects", "HEAD"], repo.path());
    assert_cli_success(&baseline, "baseline");
    let baseline = String::from_utf8_lossy(&baseline.stdout).to_string();
    let two = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:two.t"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    assert!(!two.is_empty(), "blob oid");
    let loose = repo
        .path()
        .join(".libra")
        .join("objects")
        .join(&two[..2])
        .join(&two[2..]);
    std::fs::remove_file(&loose).expect("delete the loose blob");
    let without_two: String = baseline
        .lines()
        .filter(|line| !line.ends_with(" two.t"))
        .map(|line| format!("{line}\n"))
        .collect();

    // AC1/AC2: the default action and `error` both fail closed.
    for args in [
        vec!["rev-list", "--objects", "HEAD"],
        vec!["rev-list", "--objects", "--missing=error", "HEAD"],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-002"),
            "{args:?} code"
        );
    }

    // AC3: `allow-any` drops the missing row.
    let out = run_libra_command(
        &["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), without_two, "AC3");

    // AC4: `print` drops it and appends `?<oid>` after the ordinary rows.
    let out = run_libra_command(
        &["rev-list", "--objects", "--missing=print", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "AC4");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{without_two}?{two}\n"),
        "AC4"
    );

    // AC6: no promisor concept, so `allow-promisor` is fail-closed.
    let out = run_libra_command(
        &["rev-list", "--objects", "--missing=allow-promisor", "HEAD"],
        repo.path(),
    );
    assert!(!out.status.success(), "AC6 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-002"),
        "AC6 code"
    );

    // AC7: unknown actions are usage errors.
    let out = run_libra_command(
        &["rev-list", "--objects", "--missing=bogus", "HEAD"],
        repo.path(),
    );
    assert!(!out.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC7 code"
    );
}

/// PM-03 AC5: a missing subtree stops the descent and is printed as `?<tree>`.
#[test]
fn rev_list_missing_print_reports_a_missing_subtree() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    run_libra_command(&["config", "set", "user.name", "t"], repo.path());
    run_libra_command(&["config", "set", "user.email", "t@t"], repo.path());
    std::fs::create_dir_all(repo.path().join("sub")).expect("mkdir sub");
    std::fs::write(repo.path().join("sub/deep.t"), "deep\n").expect("write deep");
    std::fs::write(repo.path().join("two.t"), "two\n").expect("write two");
    assert_cli_success(
        &run_libra_command(&["add", "sub/deep.t", "two.t"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
        "commit",
    );
    let baseline = run_libra_command(&["rev-list", "--objects", "HEAD"], repo.path());
    assert_cli_success(&baseline, "baseline");
    let baseline = String::from_utf8_lossy(&baseline.stdout).to_string();
    let oid_of = |suffix: &str| -> String {
        baseline
            .lines()
            .find(|line| line.ends_with(suffix))
            .and_then(|line| line.split(' ').next())
            .unwrap_or_default()
            .to_string()
    };
    let sub_tree = oid_of(" sub");
    let two = oid_of(" two.t");
    assert!(!sub_tree.is_empty() && !two.is_empty(), "fixture oids");
    for oid in [&sub_tree, &two] {
        let loose = repo
            .path()
            .join(".libra")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        std::fs::remove_file(&loose).expect("delete loose object");
    }
    let expected: String = baseline
        .lines()
        .filter(|line| {
            !line.ends_with(" sub") && !line.ends_with(" sub/deep.t") && !line.ends_with(" two.t")
        })
        .map(|line| format!("{line}\n"))
        .collect();

    let out = run_libra_command(
        &["rev-list", "--objects", "--missing=print", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "AC5");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let ordinary: String = text
        .lines()
        .filter(|line| !line.starts_with('?'))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(ordinary, expected, "AC5 dropped rows");
    let questions: Vec<&str> = text.lines().filter(|line| line.starts_with('?')).collect();
    assert_eq!(questions.len(), 2, "AC5 markers: {text}");
    assert!(
        questions.contains(&format!("?{sub_tree}").as_str()),
        "AC5 tree"
    );
    assert!(questions.contains(&format!("?{two}").as_str()), "AC5 blob");
    // The `?` lines come after every ordinary row.
    let first_question = text
        .lines()
        .position(|line| line.starts_with('?'))
        .expect("markers");
    assert!(
        text.lines()
            .skip(first_question)
            .all(|line| line.starts_with('?')),
        "AC5 placement: {text}"
    );
}

#[test]
fn test_rev_list_no_walk_matrix() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "second", "--no-verify"],
            repo.path(),
            &[
                ("GIT_AUTHOR_DATE", "2030-01-01 00:00:00 +0000"),
                ("GIT_COMMITTER_DATE", "2030-01-01 00:00:00 +0000"),
            ],
        ),
        "commit",
    );
    std::fs::write(repo.path().join("third.txt"), "third\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "third.txt"], repo.path()),
        "add third",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "third", "--no-verify"],
            repo.path(),
            &[
                ("GIT_AUTHOR_DATE", "2031-01-01 00:00:00 +0000"),
                ("GIT_COMMITTER_DATE", "2031-01-01 00:00:00 +0000"),
            ],
        ),
        "commit third",
    );
    let head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();
    let parent =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], repo.path()).stdout)
            .trim()
            .to_string();
    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, repo.path());
        assert_cli_success(&out, "rev-list");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // Input order parent -> head, but sorted mode emits newest first.
    let sorted = lines(&["rev-list", "--no-walk", "HEAD~1", "HEAD"]);
    assert_eq!(sorted, [head.clone(), parent.clone()], "sorted");
    let unsorted = lines(&["rev-list", "--no-walk=unsorted", "HEAD~1", "HEAD"]);
    assert_eq!(unsorted, [parent.clone(), head.clone()], "unsorted");
    let walked = lines(&["rev-list", "--no-walk", "--do-walk", "HEAD~1", "HEAD"]);
    assert!(walked.len() > 2, "do-walk walks ancestors: {walked:?}");
    assert_eq!(walked[0], head, "do-walk newest first");
    let invalid = run_libra_command(&["rev-list", "--no-walk=bogus", "HEAD"], repo.path());
    assert_eq!(invalid.status.code(), Some(129));
}

#[test]
fn test_rev_list_disk_usage_matrix() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "commit",
    );
    let raw = run_libra_command(&["rev-list", "--disk-usage=raw", "HEAD"], repo.path());
    assert_cli_success(&raw, "raw");
    let raw_text = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    assert!(raw_text.parse::<u64>().expect("numeric raw bytes") > 0);
    let default_raw = run_libra_command(&["rev-list", "--disk-usage", "HEAD"], repo.path());
    assert_cli_success(&default_raw, "default raw");
    assert_eq!(
        String::from_utf8_lossy(&default_raw.stdout).trim(),
        raw_text,
        "bare --disk-usage defaults to raw bytes"
    );
    let human = run_libra_command(&["rev-list", "--disk-usage=human", "HEAD"], repo.path());
    assert_cli_success(&human, "human");
    let human_text = String::from_utf8_lossy(&human.stdout).trim().to_string();
    assert!(
        human_text.ends_with(" bytes")
            || human_text.ends_with(" byte")
            || human_text.ends_with(" KiB")
            || human_text.ends_with(" MiB")
            || human_text.ends_with(" GiB"),
        "human format: {human_text}"
    );
    let invalid = run_libra_command(&["rev-list", "--disk-usage=bogus", "HEAD"], repo.path());
    assert_eq!(invalid.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains(
            "invalid value for '--disk-usage=<format>': 'bogus', the only allowed format is 'human'"
        ),
        "{invalid:?}"
    );
}

#[test]
fn test_rev_list_objects_edge_order() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "commit",
    );
    let out = run_libra_command(&["rev-list", "--objects-edge", "HEAD~1..HEAD"], repo.path());
    assert_cli_success(&out, "objects-edge");
    let lines: Vec<&str> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>()
        .leak()
        .iter()
        .map(String::as_str)
        .collect();
    assert!(lines[0].starts_with('-'), "edge marker first: {lines:?}");
    assert!(!lines[1].starts_with('-'), "commit follows edge: {lines:?}");
}

/// Collect a deterministic inventory (`relative_path -> sha256_hex`) of all
/// files under `objects_dir` for PM-33 AC5 / failure-path invariants.
fn snapshot_objects_inventory(
    objects_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, String> {
    use sha2::{Digest, Sha256};

    assert!(
        objects_dir.is_dir(),
        "expected bare objects directory at {}",
        objects_dir.display()
    );
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![objects_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read objects dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(objects_dir)
                    .expect("strip objects_dir")
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read(&path).expect("read object file");
                let digest = hex::encode(Sha256::digest(&bytes));
                out.insert(rel, digest);
            }
        }
    }
    out
}

/// PM-33 (t5616#33, #747): `rev-list --objects --missing={print,allow-promisor}`
/// on a `--no-checkout --filter=sparse:oid=main:only-one` partial clone.
#[test]
fn rev_list_missing_on_partial_clone_fixture() {
    let root = tempdir().expect("temp root");
    let source = root.path().join("source");
    std::fs::create_dir_all(&source).expect("mkdir source");
    init_repo_via_cli(&source);
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], &source),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@example.com"], &source),
        "user.email",
    );

    // Build main with one.t, two.t, and only-one (`/one.t`).
    std::fs::write(source.join("one.t"), "one\n").expect("write one.t");
    std::fs::write(source.join("two.t"), "two\n").expect("write two.t");
    std::fs::write(source.join("only-one"), "/one.t\n").expect("write only-one");
    assert_cli_success(
        &run_libra_command(&["add", "one.t", "two.t", "only-one"], &source),
        "add main files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main commit", "--no-verify"], &source),
        "commit main",
    );

    // Record E = full object listing on S for HEAD (main).
    let full_e_out = run_libra_command(&["rev-list", "--objects", "HEAD"], &source);
    assert_cli_success(&full_e_out, "source rev-list --objects HEAD");
    let full_e = String::from_utf8_lossy(&full_e_out.stdout).to_string();

    let rev_parse = |spec: &str, dir: &std::path::Path| -> String {
        let out = run_libra_command(&["rev-parse", spec], dir);
        assert_cli_success(&out, &format!("rev-parse {spec}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let only_one_oid = rev_parse("HEAD:only-one", &source);
    let two_oid = rev_parse("HEAD:two.t", &source);

    // Build expected outputs from E preserving exact ordering of missing objects.
    let mut kept_lines = Vec::new();
    let mut missing_in_order = Vec::new();
    for line in full_e.lines() {
        if line == format!("{only_one_oid} only-one") {
            missing_in_order.push(format!("?{only_one_oid}"));
        } else if line == format!("{two_oid} two.t") {
            missing_in_order.push(format!("?{two_oid}"));
        } else {
            kept_lines.push(line.to_string());
        }
    }
    assert_eq!(
        missing_in_order.len(),
        2,
        "E must contain both only-one and two.t:\n{full_e}"
    );
    let expected_allow_promisor = format!("{}\n", kept_lines.join("\n"));
    let expected_print = format!(
        "{}\n{}\n",
        kept_lines.join("\n"),
        missing_in_order.join("\n")
    );

    // Create side branch with three.t (Cs), then switch back to main.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], &source),
        "switch -c side",
    );
    std::fs::write(source.join("three.t"), "three\n").expect("write three.t");
    assert_cli_success(
        &run_libra_command(&["add", "three.t"], &source),
        "add three.t",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side commit", "--no-verify"], &source),
        "commit side",
    );
    let cs_oid = rev_parse("HEAD", &source);
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &source),
        "switch back to main",
    );

    // Partial clone D with `--no-checkout --filter=sparse:oid=main:only-one` so
    // `refs/remotes/origin/*` tracking refs are populated (matching Libra's
    // promisor attribution rule) without triggering checkout lazy-fetches.
    let dest = root.path().join("dest");
    let source_url = format!("file://{}", source.display());
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-checkout",
                "--filter=sparse:oid=main:only-one",
                &source_url,
                dest.to_str().expect("dest utf-8"),
            ],
            root.path(),
        ),
        "no-checkout sparse:oid partial clone",
    );
    let objects_dir = dest.join(".libra").join("objects");
    assert!(
        objects_dir.is_dir(),
        "no-checkout clone must have .libra/objects/"
    );

    // AC3, AC4, AC5: while S is reachable, neither print nor allow-promisor lazy-fetches.
    let inv_before = snapshot_objects_inventory(&objects_dir);
    let ac3 = run_libra_command(&["rev-list", "--objects", "--missing=print", "HEAD"], &dest);
    assert_cli_success(&ac3, "AC3: --missing=print with reachable source");
    assert_eq!(
        String::from_utf8_lossy(&ac3.stdout),
        expected_print,
        "AC3 stdout mismatch"
    );

    let ac4 = run_libra_command(
        &["rev-list", "--objects", "--missing=allow-promisor", "HEAD"],
        &dest,
    );
    assert_cli_success(&ac4, "AC4: --missing=allow-promisor with reachable source");
    assert_eq!(
        String::from_utf8_lossy(&ac4.stdout),
        expected_allow_promisor,
        "AC4 stdout mismatch"
    );

    let inv_after = snapshot_objects_inventory(&objects_dir);
    assert_eq!(
        inv_before, inv_after,
        "AC5: local object inventory must be identical (no lazy fetch)"
    );

    // Verify D has `<Cs> refs/remotes/origin/side` before AC7.
    let show_ref_before = run_libra_command(&["show-ref"], &dest);
    assert_cli_success(&show_ref_before, "show-ref before prune");
    let show_ref_before_str = String::from_utf8_lossy(&show_ref_before.stdout);
    let expected_side_ref = format!("{cs_oid} refs/remotes/origin/side");
    assert!(
        show_ref_before_str.lines().any(|l| l == expected_side_ref),
        "expected `{expected_side_ref}` in show-ref:\n{show_ref_before_str}"
    );

    // AC7: Cs's missing three.t is reachable from refs/remotes/origin/side -> exit 0.
    let ac7 = run_libra_command(
        &["rev-list", "--objects", "--missing=allow-promisor", &cs_oid],
        &dest,
    );
    assert_cli_success(&ac7, "AC7: allow-promisor skips three.t via origin/side");

    // Prepare AC8: delete side in S and prune origin in D.
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "side"], &source),
        "delete side in source",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "prune", "origin"], &dest),
        "remote prune origin in dest",
    );
    let show_ref_after = run_libra_command(&["show-ref"], &dest);
    assert_cli_success(&show_ref_after, "show-ref after prune");
    let show_ref_after_str = String::from_utf8_lossy(&show_ref_after.stdout);
    assert!(
        !show_ref_after_str.contains("refs/remotes/origin/side"),
        "refs/remotes/origin/side must be pruned:\n{show_ref_after_str}"
    );

    // AC8: after pruning origin/side, three.t is no longer promisor-attributed -> LBR-REPO-002.
    let inv_before_ac8 = snapshot_objects_inventory(&objects_dir);
    let ac8 = run_libra_command(
        &["rev-list", "--objects", "--missing=allow-promisor", &cs_oid],
        &dest,
    );
    assert!(!ac8.status.success(), "AC8 must fail after prune");
    assert!(
        String::from_utf8_lossy(&ac8.stderr).contains("LBR-REPO-002"),
        "AC8 must report LBR-REPO-002, got: {}",
        String::from_utf8_lossy(&ac8.stderr)
    );
    let inv_after_ac8 = snapshot_objects_inventory(&objects_dir);
    assert_eq!(
        inv_before_ac8, inv_after_ac8,
        "AC8 failure-path invariant: local object inventory unchanged"
    );

    // Make promisor source S unreachable by renaming it, then verify AC1 and AC2.
    let moved_source = root.path().join("source-unreachable");
    std::fs::rename(&source, &moved_source).expect("rename source");

    let ac1 = run_libra_command(&["rev-list", "--objects", "--missing=print", "HEAD"], &dest);
    assert_cli_success(&ac1, "AC1: --missing=print with unreachable source");
    assert_eq!(
        String::from_utf8_lossy(&ac1.stdout),
        expected_print,
        "AC1 stdout mismatch"
    );

    let ac2 = run_libra_command(
        &["rev-list", "--objects", "--missing=allow-promisor", "HEAD"],
        &dest,
    );
    assert_cli_success(
        &ac2,
        "AC2: --missing=allow-promisor with unreachable source",
    );
    assert_eq!(
        String::from_utf8_lossy(&ac2.stdout),
        expected_allow_promisor,
        "AC2 stdout mismatch"
    );

    // AC6: locally created blob via fast-import on refs/heads/local, delete loose object -> LBR-REPO-002.
    let fast_import_stream = "blob\nmark :1\ndata 6\nlocal\n\ncommit refs/heads/local\nmark :2\ncommitter L <l@x> 1700000000 +0000\ndata 2\nl\nM 100644 :1 local.t\n\n";
    let fi = run_libra_command_with_stdin(&["fast-import"], &dest, fast_import_stream);
    assert_cli_success(&fi, "fast-import refs/heads/local");
    let local_blob = rev_parse("refs/heads/local:local.t", &dest);
    let loose_local = objects_dir.join(&local_blob[..2]).join(&local_blob[2..]);
    assert!(
        loose_local.is_file(),
        "expected loose local blob at {}",
        loose_local.display()
    );
    std::fs::remove_file(&loose_local).expect("remove loose local blob");

    let inv_before_ac6 = snapshot_objects_inventory(&objects_dir);
    let ac6 = run_libra_command(
        &[
            "rev-list",
            "--objects",
            "--missing=allow-promisor",
            "refs/heads/local",
        ],
        &dest,
    );
    assert!(
        !ac6.status.success(),
        "AC6 must fail for non-promisor local blob"
    );
    assert!(
        String::from_utf8_lossy(&ac6.stderr).contains("LBR-REPO-002"),
        "AC6 must report LBR-REPO-002, got: {}",
        String::from_utf8_lossy(&ac6.stderr)
    );
    let inv_after_ac6 = snapshot_objects_inventory(&objects_dir);
    assert_eq!(
        inv_before_ac6, inv_after_ac6,
        "AC6 failure-path invariant: local object inventory unchanged"
    );
}

/// LG-25 (M-INTEROP I6): regression guard for `rev-list --objects HEAD` and
/// `rev-list --objects HEAD~1..HEAD` object ordering and path annotations.
#[test]
fn test_rev_list_objects_order_matches_git() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::create_dir_all(p.join("dir")).expect("create dir");
    std::fs::write(p.join("a.txt"), "one\n").expect("write a.txt");
    std::fs::write(p.join("dir/b.txt"), "two\n").expect("write dir/b.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "dir/b.txt"], p),
        "add c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    std::fs::write(p.join("a.txt"), "one-v2\n").expect("modify a.txt");
    std::fs::write(p.join("c.txt"), "three\n").expect("write c.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt", "c.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let c2_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p).stdout)
            .trim()
            .to_string();
    let c2_a_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a.txt"], p).stdout)
            .trim()
            .to_string();
    let c2_c_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:c.txt"], p).stdout)
            .trim()
            .to_string();
    let dir_b_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:dir/b.txt"], p).stdout)
            .trim()
            .to_string();

    // 1. Full history `rev-list --objects HEAD`: commits newest-first, followed
    // by unique trees and blobs with relative paths.
    let all_out = run_libra_command(&["rev-list", "--objects", "HEAD"], p);
    assert_cli_success(&all_out, "rev-list --objects HEAD");
    let all_lines: Vec<&str> = std::str::from_utf8(&all_out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(all_lines[0], c2, "newest commit must come first");
    assert_eq!(all_lines[1], c1, "parent commit must come second");
    let mut seen_oids = std::collections::HashSet::new();
    for line in &all_lines {
        let oid = line.split_whitespace().next().expect("oid column");
        assert!(
            oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected 40-hex oid in `{line}`"
        );
        assert!(seen_oids.insert(oid), "duplicate oid `{oid}` in --objects");
    }
    assert!(
        all_lines.contains(&format!("{c2_a_blob} a.txt").as_str()),
        "HEAD --objects must list a.txt: {all_lines:?}"
    );
    assert!(
        all_lines.contains(&format!("{c2_c_blob} c.txt").as_str()),
        "HEAD --objects must list c.txt: {all_lines:?}"
    );
    assert!(
        all_lines.contains(&format!("{dir_b_blob} dir/b.txt").as_str()),
        "HEAD --objects must list dir/b.txt: {all_lines:?}"
    );

    // 2. Range `rev-list --objects HEAD~1..HEAD`: only objects introduced by c2
    // in Git traversal order (commit -> root tree -> sorted newly introduced entries).
    let range_out = run_libra_command(&["rev-list", "--objects", "HEAD~1..HEAD"], p);
    assert_cli_success(&range_out, "rev-list --objects HEAD~1..HEAD");
    let range_lines: Vec<&str> = std::str::from_utf8(&range_out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        range_lines,
        vec![
            c2.as_str(),
            &format!("{c2_tree} "),
            &format!("{c2_a_blob} a.txt"),
            &format!("{c2_c_blob} c.txt"),
        ],
        "HEAD~1..HEAD --objects must exclude parent objects and match Git order"
    );
}

/// Regression (Wave-R Finding #4): corrupt root and child trees must fail closed
/// across `rev-list --objects`, `--missing={allow-any,print}`, `--filter=tree:2`,
/// and `--indexed-objects` rather than silently truncating descendants.
#[test]
fn test_rev_list_objects_fails_closed_on_corrupt_root_and_child_trees() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    std::fs::write(p.join("a.txt"), "alpha\n").expect("write a.txt");
    std::fs::write(p.join("sub/deep.txt"), "deep\n").expect("write sub/deep.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "sub/deep.txt"], p),
        "add files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    let root_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p).stdout)
            .trim()
            .to_string();
    let sub_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:sub"], p).stdout)
            .trim()
            .to_string();
    assert!(!root_tree.is_empty() && !sub_tree.is_empty());

    let loose_path = |oid: &str| p.join(".libra/objects").join(&oid[..2]).join(&oid[2..]);
    let sub_path = loose_path(&sub_tree);
    let root_path = loose_path(&root_tree);
    let orig_sub = std::fs::read(&sub_path).expect("read original sub tree");

    // 1. Corrupt child subtree with malformed zlib bytes: every mode must fail closed.
    std::fs::write(&sub_path, b"not-valid-zlib-tree-bytes").expect("corrupt sub tree");
    for args in [
        vec!["rev-list", "--objects", "HEAD"],
        vec!["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        vec!["rev-list", "--objects", "--missing=print", "HEAD"],
        vec!["rev-list", "--objects", "--filter=tree:3", "HEAD"],
        vec!["rev-list", "--objects", "--indexed-objects"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must fail closed on corrupt child tree, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{args:?} must not emit partial stdout on corrupt child tree: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-002"),
            "{args:?} expected LBR-REPO-002, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Corrupt child subtree with valid zlib wrapping a wrong/corrupt tree body.
    let corrupt_tree_zlib =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"tree 5\0bad!!")
            .expect("compress corrupt tree");
    std::fs::write(&sub_path, &corrupt_tree_zlib).expect("overwrite sub tree");
    let out = run_libra_command(&["rev-list", "--objects", "--missing=allow-any", "HEAD"], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "valid-zlib corrupt child tree must fail closed even under --missing=allow-any"
    );
    assert!(out.stdout.is_empty());

    // 3. Restore child subtree, then corrupt root tree: --objects, --missing=allow-any,
    //    and --indexed-objects must all fail closed.
    std::fs::write(&sub_path, &orig_sub).expect("restore sub tree");
    std::fs::write(&root_path, b"corrupt-root-tree").expect("corrupt root tree");
    for args in [
        vec!["rev-list", "--objects", "HEAD"],
        vec!["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        vec!["rev-list", "--objects", "--indexed-objects"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must fail closed on corrupt root tree, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-002"),
            "{args:?} expected LBR-REPO-002, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Regression (Wave-R Finding #5): a loose tree declaring a payload larger than
/// the per-tree bounded read cap must be rejected before allocation/decoding.
#[test]
fn test_rev_list_objects_fails_closed_on_oversized_tree_header() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    std::fs::write(p.join("sub/deep.txt"), "deep\n").expect("write sub/deep.txt");
    assert_cli_success(
        &run_libra_command(&["add", "sub/deep.txt"], p),
        "add sub/deep.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    let sub_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:sub"], p).stdout)
            .trim()
            .to_string();
    let sub_path = p
        .join(".libra/objects")
        .join(&sub_tree[..2])
        .join(&sub_tree[2..]);
    // Write only a 14-byte header declaring a 64 MiB tree (> 32 MiB cap); bounded
    // reading must reject the declaration immediately without allocating 64 MiB.
    let oversized_header =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"tree 67108864\0")
            .expect("compress oversized header");
    std::fs::write(&sub_path, &oversized_header).expect("overwrite sub tree");

    for args in [
        vec!["rev-list", "--objects", "HEAD"],
        vec!["rev-list", "--objects", "--indexed-objects"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must fail closed on oversized tree header, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-002") && stderr.contains("exceeds preview limit"),
            "{args:?} expected bounded read refusal, got:\n{stderr}"
        );
    }
}

/// Regression (Wave-R Finding #4): an unreadable loose tree file (EACCES) must
/// fail closed with `LBR-IO-001` instead of being silently treated as missing.
#[cfg(unix)]
#[test]
fn test_rev_list_objects_fails_closed_on_unreadable_tree() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses chmod 000 permission checks on Unix.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::create_dir_all(p.join("sub")).expect("mkdir sub");
    std::fs::write(p.join("sub/deep.txt"), "deep\n").expect("write sub/deep.txt");
    assert_cli_success(
        &run_libra_command(&["add", "sub/deep.txt"], p),
        "add sub/deep.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    let sub_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:sub"], p).stdout)
            .trim()
            .to_string();
    let sub_path = p
        .join(".libra/objects")
        .join(&sub_tree[..2])
        .join(&sub_tree[2..]);

    std::fs::set_permissions(&sub_path, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000 sub tree");

    let results: Vec<_> = [
        vec!["rev-list", "--objects", "HEAD"],
        vec!["rev-list", "--objects", "--missing=allow-any", "HEAD"],
        vec!["rev-list", "--objects", "--indexed-objects"],
    ]
    .into_iter()
    .map(|args| {
        let out = run_libra_command(&args, p);
        (args, out)
    })
    .collect();

    // Always restore permissions before asserting so tempdir cleanup succeeds.
    let _ = std::fs::set_permissions(&sub_path, std::fs::Permissions::from_mode(0o644));

    for (args, out) in results {
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must fail closed on unreadable tree, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-IO-001"),
            "{args:?} expected LBR-IO-001, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Regression (Wave-R R2 Finding #1): endpoint type probing must use header-only
/// streaming probes (never allocating oversized blob/tree payloads), while
/// oversized tag endpoints fail closed before allocation.
#[test]
fn test_rev_list_endpoint_probe_bounds_oversized_blob_tree_and_tag_headers() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    let write_header_only_loose = |oid_hex: &str, header: &[u8]| {
        let obj_path = p
            .join(".libra/objects")
            .join(&oid_hex[..2])
            .join(&oid_hex[2..]);
        std::fs::create_dir_all(obj_path.parent().expect("shard dir")).expect("mkdir shard");
        let compressed = libra::utils::client_storage::ClientStorage::compress_zlib(header)
            .expect("compress header");
        std::fs::write(&obj_path, &compressed).expect("write loose header");
    };

    let big_blob = "1111111111111111111111111111111111111111";
    let big_tree = "2222222222222222222222222222222222222222";
    let big_tag = "3333333333333333333333333333333333333333";
    write_header_only_loose(big_blob, b"blob 67108864\0");
    write_header_only_loose(big_tree, b"tree 67108864\0");
    write_header_only_loose(big_tag, b"tag 67108864\0");

    // 1. Oversized blob/tree endpoints without --objects probe headers only and succeed with 0 commits.
    let blob_plain = run_libra_command(&["rev-list", big_blob], p);
    assert_cli_success(&blob_plain, "rev-list <64MiB-blob-header>");
    assert!(blob_plain.stdout.is_empty());

    let blob_objs = run_libra_command(&["rev-list", "--objects", big_blob], p);
    assert_cli_success(&blob_objs, "rev-list --objects <64MiB-blob-header>");
    assert_eq!(
        String::from_utf8_lossy(&blob_objs.stdout),
        format!("{big_blob} \n")
    );

    let tree_plain = run_libra_command(&["rev-list", big_tree], p);
    assert_cli_success(&tree_plain, "rev-list <64MiB-tree-header>");
    assert!(tree_plain.stdout.is_empty());

    // 2. Oversized tree endpoint with --objects is rejected by the bounded tree loader before allocation.
    let tree_objs = run_libra_command(&["rev-list", "--objects", big_tree], p);
    assert_eq!(tree_objs.status.code(), Some(128));
    assert!(tree_objs.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&tree_objs.stderr);
    assert!(
        stderr.contains("LBR-REPO-002") && stderr.contains("exceeds preview limit"),
        "expected bounded tree refusal, got:\n{stderr}"
    );

    // 3. Oversized tag endpoint is rejected by the bounded tag peeler before allocation.
    let tag_out = run_libra_command(&["rev-list", big_tag], p);
    assert_eq!(tag_out.status.code(), Some(128));
    assert!(tag_out.stdout.is_empty());
    let tag_stderr = String::from_utf8_lossy(&tag_out.stderr);
    assert!(
        tag_stderr.contains("LBR-REPO-002") && tag_stderr.contains("exceeds preview limit"),
        "expected bounded tag refusal, got:\n{tag_stderr}"
    );
}

/// Regression (Wave-R R2 Finding #2): all 4 commit history selection paths
/// (date-priority, --no-walk, --first-parent, and reachable BFS) must enforce
/// per-commit read bounds before allocation/decoding.
#[test]
fn test_rev_list_commit_history_walks_reject_oversized_commit_header() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::write(p.join("a.txt"), "one\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    std::fs::write(p.join("a.txt"), "two\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let loose_path = |oid: &str| p.join(".libra/objects").join(&oid[..2]).join(&oid[2..]);
    let oversized_commit =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"commit 8388608\0")
            .expect("compress 8 MiB commit header");

    // 1. Overwrite parent commit c1 with an 8 MiB commit header (> 4 MiB cap):
    //    date-priority, first-parent, and general BFS must all reject before allocation.
    let c1_orig = std::fs::read(loose_path(&c1)).expect("read c1");
    std::fs::write(loose_path(&c1), &oversized_commit).expect("overwrite c1");
    for args in [
        vec!["rev-list", "HEAD"],
        vec!["rev-list", "--first-parent", "--reverse", "HEAD"],
        vec!["rev-list", "--reverse", "HEAD"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must reject oversized parent commit, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-002") && stderr.contains("exceeds preview limit"),
            "{args:?} expected bounded commit refusal, got:\n{stderr}"
        );
    }

    // 2. Restore c1 and overwrite tip commit c2: --no-walk must also reject before allocation.
    std::fs::write(loose_path(&c1), &c1_orig).expect("restore c1");
    std::fs::write(loose_path(&c2), &oversized_commit).expect("overwrite c2");
    let no_walk = run_libra_command(&["rev-list", "--no-walk", "HEAD"], p);
    assert_eq!(no_walk.status.code(), Some(128));
    assert!(no_walk.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&no_walk.stderr);
    assert!(
        stderr.contains("LBR-REPO-002") && stderr.contains("exceeds preview limit"),
        "--no-walk expected bounded commit refusal, got:\n{stderr}"
    );
}

/// Regression (Wave-R R3 Findings #1 & #2): `rev-list` revision resolution must
/// enforce bounded tag reads (1 MiB) and tag peel depth (<= 64) on `tag^{commit}`,
/// `tag^{}`, and `tag...HEAD` before allocation, and `--tags`/`--all` ref loading
/// must never materialize oversized non-commit objects.
#[test]
fn test_rev_list_spec_peel_bounds_oversized_tag_and_deep_tag_chain() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let write_header_only_loose = |oid_hex: &str, header: &[u8]| {
        let obj_path = p
            .join(".libra/objects")
            .join(&oid_hex[..2])
            .join(&oid_hex[2..]);
        std::fs::create_dir_all(obj_path.parent().expect("shard dir")).expect("mkdir shard");
        let compressed = libra::utils::client_storage::ClientStorage::compress_zlib(header)
            .expect("compress header");
        std::fs::write(&obj_path, &compressed).expect("write loose header");
    };

    // 1. Oversized loose tag headers (2 MiB and 64 MiB) fail closed on `^{commit}`, `^{}`, and `...HEAD`.
    let tag_2m = "4444444444444444444444444444444444444444";
    let tag_64m = "5555555555555555555555555555555555555555";
    write_header_only_loose(tag_2m, b"tag 2097152\0");
    write_header_only_loose(tag_64m, b"tag 67108864\0");

    for spec in [
        format!("{tag_2m}^{{commit}}"),
        format!("{tag_64m}^{{commit}}"),
        format!("{tag_64m}^{{}}"),
        format!("{tag_64m}...HEAD"),
    ] {
        let out = run_libra_command(&["rev-list", &spec], p);
        assert!(
            !out.status.success(),
            "rev-list {spec} must fail closed on oversized tag header"
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-002") || stderr.contains("LBR-IO-001"),
            "rev-list {spec} expected fail-closed storage/corrupt error, got:\n{stderr}"
        );
    }

    // 2. A 66-hop nested annotated tag chain exceeds the 64-hop peel limit and fails closed.
    let mut current_oid = head_oid.clone();
    let mut current_type = "commit";
    for hop in 0..66 {
        let body = format!(
            "object {current_oid}\ntype {current_type}\ntag hop-{hop}\ntagger T <t@t> 100 +0000\n\nhop {hop}\n"
        );
        let full = format!("tag {}\0{body}", body.len());
        let hash = git_internal::hash::ObjectHash::from_type_and_data(
            git_internal::internal::object::types::ObjectType::Tag,
            body.as_bytes(),
        );
        let oid_hex = hash.to_string();
        let obj_path = p
            .join(".libra/objects")
            .join(&oid_hex[..2])
            .join(&oid_hex[2..]);
        std::fs::create_dir_all(obj_path.parent().expect("shard dir")).expect("mkdir shard");
        let compressed =
            libra::utils::client_storage::ClientStorage::compress_zlib(full.as_bytes())
                .expect("compress tag");
        std::fs::write(&obj_path, &compressed).expect("write loose tag");
        current_oid = oid_hex;
        current_type = "tag";
    }
    let deep_peel = run_libra_command(&["rev-list", &format!("{current_oid}^{{commit}}")], p);
    assert!(
        !deep_peel.status.success(),
        "66-hop tag^{{commit}} must fail closed"
    );
    assert!(deep_peel.stdout.is_empty());
    let deep_stderr = String::from_utf8_lossy(&deep_peel.stderr);
    assert!(
        deep_stderr.contains("LBR-REPO-002") && deep_stderr.contains("tag peel depth exceeded"),
        "expected tag peel depth refusal, got:\n{deep_stderr}"
    );
}

/// Regression (Wave-R R3 Findings #3, #4, #5): `--cherry*`, `--boundary`, and
/// `--header` must enforce bounded reads and the shared walk budget before
/// allocation.
#[test]
fn test_rev_list_boundary_header_and_cherry_reject_oversized_objects() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::write(p.join("a.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base_commit = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "switch -c feature",
    );
    std::fs::write(p.join("a.txt"), "changed\n").expect("write feature change");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add feature");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat", "--no-verify"], p),
        "commit feature",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("a.txt"), "changed\n").expect("write main change");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-change", "--no-verify"], p),
        "commit main",
    );
    let main_commit = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let changed_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a.txt"], p).stdout)
            .trim()
            .to_string();

    let loose_path = |oid: &str| p.join(".libra/objects").join(&oid[..2]).join(&oid[2..]);

    // 1. `--cherry*` rejects a 64 MiB loose blob header before allocation.
    let blob_orig = std::fs::read(loose_path(&changed_blob)).expect("read blob");
    let oversized_blob =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"blob 67108864\0")
            .expect("compress 64 MiB blob header");
    std::fs::write(loose_path(&changed_blob), &oversized_blob).expect("overwrite blob");
    for flag in ["--cherry", "--cherry-pick", "--cherry-mark"] {
        let out = run_libra_command(&["rev-list", flag, "main...feature"], p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "rev-list {flag} must reject oversized blob header, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-002") && stderr.contains("exceeds preview limit"),
            "rev-list {flag} expected bounded blob refusal, got:\n{stderr}"
        );
    }
    std::fs::write(loose_path(&changed_blob), &blob_orig).expect("restore blob");

    // 2. `--boundary` and `--header --boundary` reject an oversized 8 MiB boundary commit header.
    let base_orig = std::fs::read(loose_path(&base_commit)).expect("read base commit");
    let oversized_commit =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"commit 8388608\0")
            .expect("compress 8 MiB commit header");
    std::fs::write(loose_path(&base_commit), &oversized_commit).expect("overwrite base commit");
    for args in [
        vec!["rev-list", "--boundary", "-n", "1", "main"],
        vec!["rev-list", "--header", "--boundary", "-n", "1", "main"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must reject oversized boundary commit, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-002") && stderr.contains("exceeds preview limit"),
            "{args:?} expected bounded commit refusal, got:\n{stderr}"
        );
    }
    std::fs::write(loose_path(&base_commit), &base_orig).expect("restore base commit");

    // 3. `--header` rejects an oversized tip commit header before allocation.
    std::fs::write(loose_path(&main_commit), &oversized_commit).expect("overwrite main commit");
    let hdr_out = run_libra_command(&["rev-list", "--header", "-n", "1", "main"], p);
    assert_eq!(hdr_out.status.code(), Some(128));
    assert!(hdr_out.stdout.is_empty());
    let hdr_stderr = String::from_utf8_lossy(&hdr_out.stderr);
    assert!(
        hdr_stderr.contains("LBR-REPO-002") && hdr_stderr.contains("exceeds preview limit"),
        "--header expected bounded commit refusal, got:\n{hdr_stderr}"
    );
}

/// Regression (Wave-R R4 Items #1 & #2): global `:/<pattern>` message search
/// must read tag ref OIDs directly without unbounded `tag::list()` object loads
/// (skipping valid non-commit blob tags via header-only probes) and must
/// propagate oversized/corrupt tag peel errors fail-closed instead of swallowing
/// them.
#[test]
fn test_rev_list_message_search_bounds_tags_and_propagates_peel_errors() {
    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "needle message", "--no-verify"], p),
        "commit init",
    );
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:a.txt"], p).stdout)
            .trim()
            .to_string();

    let loose_path = |oid: &str| p.join(".libra/objects").join(&oid[..2]).join(&oid[2..]);

    // 1. A tag pointing to a non-commit blob (even with a 64 MiB header) is skipped via
    //    header-only probing without materializing the blob body.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/tags/big-blob", &blob_oid], p),
        "create blob tag ref",
    );
    let blob_orig = std::fs::read(loose_path(&blob_oid)).expect("read blob");
    let oversized_blob =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"blob 67108864\0")
            .expect("compress 64 MiB blob header");
    std::fs::write(loose_path(&blob_oid), &oversized_blob).expect("overwrite blob header");

    let ok_search = run_libra_command(&["rev-list", ":/needle"], p);
    assert_cli_success(&ok_search, "rev-list :/needle with 64 MiB blob tag");
    assert_eq!(String::from_utf8_lossy(&ok_search.stdout).trim(), head_oid);
    std::fs::write(loose_path(&blob_oid), &blob_orig).expect("restore blob");

    // 2. An annotated tag whose object is replaced with an oversized tag header (2 MiB / 64 MiB)
    //    must fail closed during `:/needle` instead of being silently skipped or OOMing.
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v-test", "-m", "annotated", "HEAD"], p),
        "create annotated tag",
    );
    let tag_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/v-test"], p).stdout)
            .trim()
            .to_string();
    assert_ne!(tag_oid, head_oid, "annotated tag must have its own oid");

    for header in [b"tag 2097152\0".as_slice(), b"tag 67108864\0".as_slice()] {
        let compressed = libra::utils::client_storage::ClientStorage::compress_zlib(header)
            .expect("compress oversized tag header");
        std::fs::write(loose_path(&tag_oid), &compressed).expect("overwrite tag header");

        for args in [
            ["rev-list", ":/needle"].as_slice(),
            ["rev-parse", ":/needle"].as_slice(),
        ] {
            let out = run_libra_command(args, p);
            assert!(
                !out.status.success(),
                "{args:?} must fail closed on oversized tag header {:?}",
                String::from_utf8_lossy(header)
            );
            assert!(out.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-REPO-002") || stderr.contains("LBR-IO-001"),
                "expected fail-closed storage/corrupt error for {args:?}, got:\n{stderr}"
            );
        }
    }

    // 3. Remove the corrupted tag and replace the commit loose header with an
    //    8 MiB commit header (> 4 MiB MAX_SPEC_COMMIT_BYTES); both `rev-list`
    //    and `rev-parse` must fail closed before allocating.
    assert_cli_success(
        &run_libra_command(&["tag", "-d", "v-test"], p),
        "delete v-test",
    );
    let oversized_commit =
        libra::utils::client_storage::ClientStorage::compress_zlib(b"commit 8388608\0")
            .expect("compress 8 MiB commit header");
    std::fs::write(loose_path(&head_oid), &oversized_commit).expect("overwrite commit header");
    for args in [
        ["rev-list", ":/needle"].as_slice(),
        ["rev-parse", ":/needle"].as_slice(),
    ] {
        let out = run_libra_command(args, p);
        assert!(
            !out.status.success(),
            "{args:?} must fail closed on oversized 8 MiB commit header"
        );
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-REPO-002") || stderr.contains("LBR-IO-001"),
            "expected fail-closed storage/corrupt error for {args:?}, got:\n{stderr}"
        );
    }
}

/// Regression (Wave-R R4 Item #4): `rev-list -- <path>` must include commits
/// that perform mode-only changes (`chmod +x`: 100644 -> 100755) without
/// modifying blob contents.
#[cfg(unix)]
#[test]
fn test_rev_list_pathspec_detects_mode_only_chmod_commit() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    let script = p.join("script.sh");
    std::fs::write(&script, "#!/bin/sh\necho hi\n").expect("write script.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
        .expect("chmod 0644 script.sh");
    assert_cli_success(&run_libra_command(&["add", "script.sh"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add script", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Mode-only change (`chmod +x`), keeping identical file content.
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod 0755 script.sh");
    assert_cli_success(&run_libra_command(&["add", "script.sh"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "chmod +x script", "--no-verify"], p),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2, "mode-only chmod commit must create a new commit");

    let out = run_libra_command(&["rev-list", "HEAD", "--", "script.sh"], p);
    assert_cli_success(&out, "rev-list HEAD -- script.sh");
    let commits: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        commits,
        vec![c2, c1],
        "mode-only chmod +x commit must be included by `rev-list -- script.sh`"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn plm03_rev_list_malformed_generic_ref_fails_closed_sqlite() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", "--initial-branch=main", "--vault", "false"],
            p,
            &env,
        ),
        "init sqlite repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Test User"], p, &env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "test@example.com"], p, &env),
        "config user.email",
    );
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "init", "--no-verify"], p, &env),
        "commit",
    );
    let head_oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["update-ref", "refs/custom/bad", &head_oid], p, &env),
        "create generic ref",
    );

    let db_path = p.join(".libra/libra.db");
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    rt.block_on(async {
        let url = format!("sqlite://{}?mode=rw", db_path.display());
        let db = Database::connect(&url).await.expect("connect sqlite");
        let stmt = Statement::from_string(
            db.get_database_backend(),
            "UPDATE generic_reference SET target_oid = 'zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz' WHERE name = 'refs/custom/bad'".to_string(),
        );
        let res = db.execute_raw(stmt).await.expect("corrupt generic_reference");
        assert_eq!(res.rows_affected(), 1);
    });

    let out = run_libra_command_with_env(
        &["rev-list", "--all"],
        p,
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_ERROR_JSON", "1"),
        ],
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty());
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002", "stderr={stderr}");
    assert!(
        stderr.contains("failed to list generic references") && stderr.contains("refs/custom/bad"),
        "expected corrupt generic ref error on sqlite, got:\n{stderr}"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn plm03_rev_list_malformed_generic_ref_fails_closed_redb() {
    use redb::{Database, ReadableTable, TableDefinition};

    const GENERIC_REF_TABLE: TableDefinition<'static, &str, &[u8]> =
        TableDefinition::new("generic_reference");

    let repo = tempdir().expect("create tempdir");
    let p = repo.path();
    let env = [("LIBRA_STORAGE_BACKEND", "redb")];
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", "--initial-branch=main", "--vault", "false"],
            p,
            &env,
        ),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Test User"], p, &env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "test@example.com"], p, &env),
        "config user.email",
    );
    std::fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "init", "--no-verify"], p, &env),
        "commit",
    );
    let head_oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &env).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(head_oid.len(), 40);

    assert_cli_success(
        &run_libra_command_with_env(&["update-ref", "refs/custom/bad", &head_oid], p, &env),
        "create generic ref",
    );

    let redb_path = libra::storage::runtime::resolve_repo_git_redb_path(&p.join(".libra"))
        .expect("resolve git.redb path");
    {
        let db = Database::open(&redb_path).expect("open git.redb");
        let wtx = db.begin_write().expect("begin write");
        {
            let mut table = wtx
                .open_table(GENERIC_REF_TABLE)
                .expect("open generic_reference table");
            let mut raw = table
                .get("refs/custom/bad")
                .expect("read generic_reference row")
                .expect("refs/custom/bad row must exist")
                .value()
                .to_vec();
            let needle = head_oid.as_bytes();
            let pos = raw
                .windows(needle.len())
                .position(|window| window == needle)
                .expect("stored generic_reference row must contain head oid bytes");
            raw[pos..pos + needle.len()]
                .copy_from_slice(b"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz");
            table
                .insert("refs/custom/bad", raw.as_slice())
                .expect("overwrite corrupt generic_reference row");
        }
        wtx.commit()
            .expect("commit corrupted generic_reference row");
    }

    let out = run_libra_command_with_env(
        &["rev-list", "--all"],
        p,
        &[("LIBRA_STORAGE_BACKEND", "redb"), ("LIBRA_ERROR_JSON", "1")],
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty());
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002", "stderr={stderr}");
    assert!(
        stderr.contains("failed to list generic references") && stderr.contains("refs/custom/bad"),
        "expected corrupt generic ref error on redb, got:\n{stderr}"
    );
}

#[test]
fn gaw05_t6102_non_commit_parent_rev_list_objects_diagnostic() {
    // Upstream t6102-rev-list-unexpected-objects.sh#8-#9 (TC-3498):
    // test both an unborn repository and a born repository so rev-list never
    // misreports unborn HEAD when given an explicit broken commit OID.
    for is_born in [false, true] {
        let repo = if is_born {
            create_committed_repo_via_cli()
        } else {
            let dir = tempdir().expect("tempdir");
            init_repo_via_cli(dir.path());
            configure_identity_via_cli(dir.path());
            dir
        };
        let p = repo.path();

        // Create a blob via hash-object and a tree via mktree (t6102#8 setup).
        let blob_out =
            run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, "blob-data\n");
        assert_cli_success(&blob_out, "hash-object blob");
        let blob_oid = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

        let tree_input = format!("100644 blob {blob_oid}\tfile.txt\n");
        let tree_out = run_libra_command_with_stdin(&["mktree"], p, &tree_input);
        assert_cli_success(&tree_out, "mktree");
        let tree_oid = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

        let tag_body = format!(
            "object {blob_oid}\ntype blob\ntag badtag\ntagger A <a@example.com> 1700000000 +0000\n\nbad tag\n"
        );
        let tag_out = run_libra_command_with_stdin(
            &["hash-object", "-t", "tag", "-w", "--stdin"],
            p,
            &tag_body,
        );
        assert_cli_success(&tag_out, "hash-object tag");
        let tag_oid = String::from_utf8_lossy(&tag_out.stdout).trim().to_string();

        for (kind, bad_parent) in [("blob", &blob_oid), ("tree", &tree_oid), ("tag", &tag_oid)] {
            let commit_body = format!(
                "tree {tree_oid}\nparent {bad_parent}\nauthor A <a@example.com> 1700000000 +0000\ncommitter A <a@example.com> 1700000000 +0000\n\nbroken {kind} parent\n"
            );
            let commit_out = run_libra_command_with_stdin(
                &["hash-object", "-t", "commit", "-w", "--stdin"],
                p,
                &commit_body,
            );
            assert_cli_success(&commit_out, "hash-object broken commit");
            let broken_commit = String::from_utf8_lossy(&commit_out.stdout)
                .trim()
                .to_string();

            for args in [
                vec!["rev-list", "--objects", broken_commit.as_str()],
                vec!["rev-list", broken_commit.as_str()],
            ] {
                let out = run_libra_command(&args, p);
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert_eq!(
                    out.status.code(),
                    Some(128),
                    "expected exit 128 for {args:?} (born={is_born}, parent_kind={kind}), stderr:\n{stderr}"
                );
                assert!(
                    stderr.contains("not a commit") && stderr.contains(bad_parent),
                    "expected 'not a commit' with parent OID {bad_parent} for {args:?}, got:\n{stderr}"
                );
                assert!(
                    !stderr.contains("unborn"),
                    "must not misreport unborn HEAD for explicit broken commit:\n{stderr}"
                );
            }
        }
    }
}
