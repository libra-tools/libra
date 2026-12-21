//! Integration tests for `libra merge-base` and `diff A...B`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, process::Output};

use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
    run_libra_command_with_stdin,
};

fn out_trim(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn rev_parse(repo: &TempDir, rev: &str) -> String {
    out_trim(&run_libra_command(&["rev-parse", rev], repo.path()))
}

/// Build a Y-shaped history: a shared base, then divergent commits on the
/// default branch and on `feature`. Returns `(repo, base, default_tip,
/// feature_tip)`.
fn y_shaped_repo() -> (TempDir, String, String, String) {
    let repo = create_committed_repo_via_cli();
    let base = rev_parse(&repo, "HEAD");

    // Branch `feature` at the base.
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], repo.path()),
        "create feature branch",
    );

    // Advance the default branch with one commit.
    fs::write(repo.path().join("tracked.txt"), "default-change\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage default change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "default2", "--no-verify"], repo.path()),
        "commit on default branch",
    );
    let default_tip = rev_parse(&repo, "HEAD");

    // Diverge on feature with a different change.
    assert_cli_success(
        &run_libra_command(&["switch", "feature"], repo.path()),
        "switch to feature",
    );
    fs::write(repo.path().join("feature_only.txt"), "feature-change\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "feature_only.txt"], repo.path()),
        "stage feature change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature2", "--no-verify"], repo.path()),
        "commit on feature",
    );
    let feature_tip = rev_parse(&repo, "HEAD");

    assert_ne!(base, default_tip);
    assert_ne!(base, feature_tip);
    assert_ne!(default_tip, feature_tip);
    (repo, base, default_tip, feature_tip)
}

#[test]
fn merge_base_of_diverged_branches_is_the_base() {
    let (repo, base, default_tip, feature_tip) = y_shaped_repo();
    let out = run_libra_command(&["merge-base", &default_tip, &feature_tip], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "merge-base failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out_trim(&out), base);
}

#[test]
fn is_ancestor_holds_for_base_of_tip() {
    let (repo, base, default_tip, _feature_tip) = y_shaped_repo();
    let yes = run_libra_command(
        &["merge-base", "--is-ancestor", &base, &default_tip],
        repo.path(),
    );
    assert_eq!(
        yes.status.code(),
        Some(0),
        "base should be an ancestor of the tip"
    );
}

#[test]
fn is_ancestor_rejects_diverged_tips() {
    let (repo, _base, default_tip, feature_tip) = y_shaped_repo();
    let no = run_libra_command(
        &["merge-base", "--is-ancestor", &default_tip, &feature_tip],
        repo.path(),
    );
    assert_eq!(
        no.status.code(),
        Some(1),
        "diverged tips are not ancestors of each other"
    );
}

#[test]
fn all_lists_the_single_base_for_a_simple_merge() {
    let (repo, base, default_tip, feature_tip) = y_shaped_repo();
    let out = run_libra_command(
        &["merge-base", "--all", &default_tip, &feature_tip],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    let stdout = out_trim(&out);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec![base.as_str()], "a simple Y has one merge base");
}

#[test]
fn json_reports_bases() {
    let (repo, base, default_tip, feature_tip) = y_shaped_repo();
    let out = run_libra_command(
        &["--json", "merge-base", &default_tip, &feature_tip],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["bases"].as_array().unwrap().len(),
        1,
        "one base in JSON"
    );
    assert_eq!(json["data"]["bases"][0].as_str(), Some(base.as_str()));
}

#[test]
fn unresolvable_commit_is_an_error() {
    let (repo, _base, _d, _f) = y_shaped_repo();
    let out = run_libra_command(&["merge-base", "definitely-not-a-ref", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128), "bad revision exits 128");
}

#[test]
fn wrong_argument_count_is_a_usage_error() {
    let (repo, _base, _d, _f) = y_shaped_repo();
    let out = run_libra_command(&["merge-base", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "merge-base needs exactly two commits"
    );
}

/// Write a commit object verbatim (so we can build arbitrary DAGs) and return
/// its object id.
fn craft_commit(repo: &TempDir, tree: &str, parents: &[&str], message: &str) -> String {
    let mut body = format!("tree {tree}\n");
    for parent in parents {
        body.push_str(&format!("parent {parent}\n"));
    }
    body.push_str("author Test <t@e.com> 1700000000 +0000\n");
    body.push_str("committer Test <t@e.com> 1700000000 +0000\n\n");
    body.push_str(message);
    body.push('\n');
    let out = run_libra_command_with_stdin(
        &[
            "hash-object",
            "-t",
            "commit",
            "--literally",
            "-w",
            "--stdin",
        ],
        repo.path(),
        &body,
    );
    assert_cli_success(&out, "craft commit object");
    out_trim(&out)
}

/// In a criss-cross history, both branch points are lowest common ancestors,
/// so `--all` must return both — the case the old first-found walk gets wrong.
///
/// ```text
///        c0
///       /  \
///      a1   b1
///       \\ //   (mA and mB each merge both a1 and b1)
///       mA mB
/// ```
#[test]
fn all_returns_both_bases_for_criss_cross() {
    let repo = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    let tree = out_trim(&run_libra_command(&["write-tree"], repo.path()));

    let c0 = craft_commit(&repo, &tree, &[], "c0");
    let a1 = craft_commit(&repo, &tree, &[&c0], "a1");
    let b1 = craft_commit(&repo, &tree, &[&c0], "b1");
    let m_a = craft_commit(&repo, &tree, &[&a1, &b1], "mA");
    let m_b = craft_commit(&repo, &tree, &[&a1, &b1], "mB");

    let out = run_libra_command(&["merge-base", "--all", &m_a, &m_b], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "criss-cross merge-base failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = out_trim(&out);
    let mut got: Vec<&str> = stdout.lines().collect();
    got.sort_unstable();
    let mut expected = [a1.as_str(), b1.as_str()];
    expected.sort_unstable();
    assert_eq!(
        got, expected,
        "criss-cross --all must return both branch points (a1, b1)"
    );
}

/// `diff A...B` diffs from merge-base(A, B) to B, so it shows only B's changes
/// (feature_only.txt), not A's (the default-branch change to tracked.txt).
#[test]
fn diff_three_dot_uses_merge_base() {
    let (repo, _base, default_tip, feature_tip) = y_shaped_repo();
    let spec = format!("{default_tip}...{feature_tip}");
    let out = run_libra_command(&["diff", &spec], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff A...B failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let diff = String::from_utf8_lossy(&out.stdout);
    assert!(
        diff.contains("feature_only.txt"),
        "A...B should include feature's change: {diff}"
    );
    assert!(
        !diff.contains("tracked.txt"),
        "A...B should NOT include the default branch's change (it is on the A side): {diff}"
    );
}

/// MX-12 (issues/481, ADR-MX-13 §2): `--octopus`, `--independent`, and
/// `--fork-point` query modes; the modes are mutually exclusive with the
/// existing ones.
#[test]
fn merge_base_multiple_query_modes() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    let add_commit = |name: &str, body: &str| {
        fs::write(root.join(name), body).unwrap();
        super::assert_cli_success(
            &run_libra_command(&["add", name], root),
            "stage fixture file",
        );
        super::assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], root),
            "commit fixture",
        );
    };
    add_commit("c2.txt", "two\n");
    add_commit("c3.txt", "three\n");

    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    let parent = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], root).stdout)
        .trim()
        .to_string();

    // `--octopus` over a linear history is the oldest tip itself.
    let octopus = run_libra_command(
        &["merge-base", "--octopus", "HEAD", "HEAD~1", "HEAD~2"],
        root,
    );
    assert!(
        octopus.status.success(),
        "--octopus failed: {}",
        String::from_utf8_lossy(&octopus.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&octopus.stdout).trim(),
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~2"], root).stdout).trim(),
        "--octopus of a linear chain is its oldest commit"
    );

    // `--independent` drops the tips another given tip reaches.
    let independent = run_libra_command(
        &["merge-base", "--independent", "HEAD~2", "HEAD~1", "HEAD"],
        root,
    );
    assert!(independent.status.success(), "--independent failed");
    assert_eq!(
        String::from_utf8_lossy(&independent.stdout).trim(),
        head,
        "--independent keeps only the unreachable-from-others tip"
    );

    // `--fork-point <commit> <ref>` resolves through `ref`'s reflog.
    let fork = run_libra_command(&["merge-base", "--fork-point", "main", "HEAD"], root);
    assert!(
        fork.status.success(),
        "--fork-point failed: {}",
        String::from_utf8_lossy(&fork.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&fork.stdout).trim().is_empty(),
        "--fork-point must print a commit"
    );
    assert!(!parent.is_empty());

    // `--all` composes with `--octopus` (Git's M1), while other modes stay
    // mutually exclusive.
    let octopus_all = run_libra_command(
        &["merge-base", "--octopus", "--all", "HEAD", "HEAD~1"],
        root,
    );
    assert!(
        octopus_all.status.success(),
        "--all --octopus failed: {}",
        String::from_utf8_lossy(&octopus_all.stderr)
    );
    let conflict = run_libra_command(
        &["merge-base", "--octopus", "--is-ancestor", "HEAD", "HEAD~1"],
        root,
    );
    assert_eq!(
        conflict.status.code(),
        Some(129),
        "mutually exclusive modes"
    );

    // A missing reflog is not an error: Git prints nothing and exits 1.
    let empty_fork =
        run_libra_command(&["merge-base", "--fork-point", "missing-ref", "HEAD"], root);
    assert_eq!(empty_fork.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&empty_fork.stdout)
            .trim()
            .is_empty()
    );
}

/// CSR2-10 (#720 / AC3 / `TC-3443` / `t6010-merge-base.sh#8`): 3+-commit
/// `merge-base [--all] A B C` computes Git's hypothetical-merge LCA (`merge_bases_many`),
/// matching Git 2.56.0's exact output.
#[test]
fn merge_base_all_three_commits_tc3443() {
    // Build the `t6010#8` DAG in both Libra and Git:
    //       E
    //      /|\
    //     A B C
    //    /| |\|
    //   | | | |
    //   M1=merge(A,B), M2=merge(B,C), M3=merge(A,C)
    // merge-base --all M1 M2 M3:
    // hypothetical merge of (M2, M3) reaches A, B, C;
    // M1 reaches A and B; best common ancestors of M1 and {M2, M3} are BOTH A and B!
    // (Whereas `--octopus M1 M2 M3` is only E.)
    let libra_repo = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init"], libra_repo.path()),
        "libra init",
    );
    let l_tree = out_trim(&run_libra_command(&["write-tree"], libra_repo.path()));

    let l_e = craft_commit(&libra_repo, &l_tree, &[], "E");
    let l_a = craft_commit(&libra_repo, &l_tree, &[&l_e], "A");
    let l_b = craft_commit(&libra_repo, &l_tree, &[&l_e], "B");
    let l_c = craft_commit(&libra_repo, &l_tree, &[&l_e], "C");
    let l_m1 = craft_commit(&libra_repo, &l_tree, &[&l_a, &l_b], "M1");
    let l_m2 = craft_commit(&libra_repo, &l_tree, &[&l_b, &l_c], "M2");
    let l_m3 = craft_commit(&libra_repo, &l_tree, &[&l_a, &l_c], "M3");

    // Verify `--all` with 3 commits returns BOTH A and B (sorted).
    let out_all = run_libra_command(
        &["merge-base", "--all", &l_m1, &l_m2, &l_m3],
        libra_repo.path(),
    );
    assert_cli_success(&out_all, "merge-base --all M1 M2 M3");
    let mut got: Vec<String> = out_trim(&out_all).lines().map(str::to_string).collect();
    got.sort();
    let mut expected = vec![l_a.clone(), l_b.clone()];
    expected.sort();
    assert_eq!(
        got, expected,
        "merge-base --all M1 M2 M3 must return A and B"
    );

    // Verify `-a` short flag also works identically.
    let out_short = run_libra_command(
        &["merge-base", "-a", &l_m1, &l_m2, &l_m3],
        libra_repo.path(),
    );
    assert_cli_success(&out_short, "merge-base -a M1 M2 M3");
    let mut got_short: Vec<String> = out_trim(&out_short).lines().map(str::to_string).collect();
    got_short.sort();
    assert_eq!(got_short, expected);

    // Without `--all`, returns exactly 1 of {A, B}.
    let out_one = run_libra_command(&["merge-base", &l_m1, &l_m2, &l_m3], libra_repo.path());
    assert_cli_success(&out_one, "merge-base M1 M2 M3");
    let one_out = out_trim(&out_one);
    let one_lines: Vec<&str> = one_out.lines().collect();
    assert_eq!(one_lines.len(), 1);
    assert!(
        one_lines[0] == l_a || one_lines[0] == l_b,
        "single base must be A or B, got {}",
        one_lines[0]
    );

    // Confirm `--octopus` still gives strictly E (distinct from 3-commit default).
    let out_oct = run_libra_command(
        &["merge-base", "--all", "--octopus", &l_m1, &l_m2, &l_m3],
        libra_repo.path(),
    );
    assert_cli_success(&out_oct, "merge-base --all --octopus M1 M2 M3");
    assert_eq!(out_trim(&out_oct), l_e);

    // Cross-check the exact same DAG on live Git 2.56.0!
    let git_repo = tempdir().unwrap();
    let run_git = |args: &[&str], stdin: &str| {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args)
            .current_dir(git_repo.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn git");
        if let Some(mut sin) = child.stdin.take() {
            use std::io::Write;
            sin.write_all(stdin.as_bytes()).expect("write stdin");
        }
        child.wait_with_output().expect("wait git")
    };
    assert!(run_git(&["init", "-b", "main"], "").status.success());
    let g_tree = out_trim(&run_git(&["write-tree"], ""));
    let craft_git = |parents: &[&str], msg: &str| {
        let mut body = format!("tree {g_tree}\n");
        for p in parents {
            body.push_str(&format!("parent {p}\n"));
        }
        body.push_str("author Test <t@e.com> 1700000000 +0000\n");
        body.push_str("committer Test <t@e.com> 1700000000 +0000\n\n");
        body.push_str(msg);
        body.push('\n');
        let o = run_git(&["hash-object", "-t", "commit", "-w", "--stdin"], &body);
        assert!(o.status.success());
        out_trim(&o)
    };
    let g_e = craft_git(&[], "E");
    let g_a = craft_git(&[&g_e], "A");
    let g_b = craft_git(&[&g_e], "B");
    let g_c = craft_git(&[&g_e], "C");
    let g_m1 = craft_git(&[&g_a, &g_b], "M1");
    let g_m2 = craft_git(&[&g_b, &g_c], "M2");
    let g_m3 = craft_git(&[&g_a, &g_c], "M3");
    let g_all = run_git(&["merge-base", "--all", &g_m1, &g_m2, &g_m3], "");
    assert!(g_all.status.success());
    let mut g_got: Vec<String> = out_trim(&g_all).lines().map(str::to_string).collect();
    g_got.sort();
    let mut g_exp = vec![g_a, g_b];
    g_exp.sort();
    assert_eq!(g_got, g_exp, "Git 2.56.0 reference check");
}

/// Issue #1262: a single independent tip is already the reduced set.
#[test]
fn merge_base_independent_single_commit() {
    let repo = create_committed_repo_via_cli();
    let head = rev_parse(&repo, "HEAD");
    let out = run_libra_command(&["merge-base", "--independent", "HEAD"], repo.path());

    assert_eq!(
        out.status.code(),
        Some(0),
        "singleton --independent failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.stdout,
        format!("{head}\n").into_bytes(),
        "singleton --independent must print exactly the resolved commit"
    );
    assert!(
        out.stderr.is_empty(),
        "singleton --independent stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Issue #1262: Git treats this exact option combination as fatal (128).
#[test]
fn merge_base_is_ancestor_all_conflict() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["merge-base", "--is-ancestor", "--all", "HEAD", "HEAD"],
        repo.path(),
    );

    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty(), "conflict must not print a base");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: --is-ancestor and --all cannot be combined"),
        "conflict diagnostic mismatch:\n{stderr}"
    );
}

/// CSR2-10 (#720 / AC4 / `TC-3444..3446`, `TC-3448` / `t6010#13/#14/#15/#17`):
/// `--is-ancestor` exit codes (0/0/1 for ancestor/self/diverged; 129 for 0 or 1
/// args; 128 + `"--is-ancestor takes exactly two commits"` for 3+ args), plus
/// 1-arg `--fork-point <ref>`.
#[test]
fn merge_base_is_ancestor_matrix_and_arity_tc3444_tc3448() {
    let (repo, base, default_tip, feature_tip) = y_shaped_repo();
    let p = repo.path();

    // TC-3444..3446: ancestor=0, self=0, reverse/diverged=1
    assert_eq!(
        run_libra_command(&["merge-base", "--is-ancestor", &base, &default_tip], p)
            .status
            .code(),
        Some(0),
        "base is ancestor of default_tip"
    );
    assert_eq!(
        run_libra_command(&["merge-base", "--is-ancestor", &base, &base], p)
            .status
            .code(),
        Some(0),
        "commit is ancestor of itself"
    );
    assert_eq!(
        run_libra_command(&["merge-base", "--is-ancestor", &default_tip, &base], p)
            .status
            .code(),
        Some(1),
        "descendant is not ancestor of base"
    );
    assert_eq!(
        run_libra_command(
            &["merge-base", "--is-ancestor", &default_tip, &feature_tip],
            p
        )
        .status
        .code(),
        Some(1),
        "diverged tips are not ancestors"
    );

    // TC-3448: 0 args -> exit 129; 1 arg -> exit 129; 3 args -> exit 128 with exact message.
    let zero = run_libra_command(&["merge-base", "--is-ancestor"], p);
    assert_eq!(
        zero.status.code(),
        Some(129),
        "0-arg --is-ancestor must exit 129"
    );

    let one = run_libra_command(&["merge-base", "--is-ancestor", &base], p);
    assert_eq!(
        one.status.code(),
        Some(129),
        "1-arg --is-ancestor must exit 129"
    );

    let three = run_libra_command(
        &[
            "merge-base",
            "--is-ancestor",
            &base,
            &default_tip,
            &feature_tip,
        ],
        p,
    );
    assert_eq!(
        three.status.code(),
        Some(128),
        "3-arg --is-ancestor must exit 128"
    );
    let stderr = String::from_utf8_lossy(&three.stderr);
    assert!(
        stderr.contains("--is-ancestor takes exactly two commits"),
        "3-arg --is-ancestor diagnostic mismatch:\n{stderr}"
    );

    // 1-arg `--fork-point <ref>` defaults second operand to HEAD.
    let fp_one = run_libra_command(&["merge-base", "--fork-point", "main"], p);
    assert_cli_success(&fp_one, "1-arg merge-base --fork-point main");
    assert_eq!(out_trim(&fp_one), base);
}
