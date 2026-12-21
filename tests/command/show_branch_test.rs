//! Tests for `libra show-branch`.

use std::{fs, path::Path};

use super::*;

fn commit_file(repo: &Path, path: &str, content: &str, message: &str) {
    fs::write(repo.join(path), content).expect("write worktree file");
    let add = run_libra_command(&["add", path], repo);
    assert_cli_success(&add, &format!("add {path}"));
    let commit = run_libra_command(&["commit", "-m", message, "--no-verify"], repo);
    assert_cli_success(&commit, &format!("commit {message}"));
}

fn commit_file_at_date(repo: &Path, path: &str, content: &str, message: &str, date: &str) {
    fs::write(repo.join(path), content).expect("write worktree file");
    let add = run_libra_command(&["add", path], repo);
    assert_cli_success(&add, &format!("add {path}"));
    let commit = run_libra_command_with_env(
        &["commit", "-m", message, "--no-verify"],
        repo,
        &[("GIT_AUTHOR_DATE", date), ("GIT_COMMITTER_DATE", date)],
    );
    assert_cli_success(&commit, &format!("commit {message}"));
}

const T3202_BRANCHES: [&str; 10] = [
    "branch1",
    "branch2",
    "branch3",
    "branch4",
    "branch5",
    "branch6",
    "branch7",
    "branch8",
    "branch9",
    "branch10",
];

const T3202_PLAIN: &str = concat!(
    "! [branch1] branch1\n",
    " ! [branch2] branch2\n",
    "  ! [branch3] branch3\n",
    "   ! [branch4] branch4\n",
    "    ! [branch5] branch5\n",
    "     ! [branch6] branch6\n",
    "      ! [branch7] branch7\n",
    "       ! [branch8] branch8\n",
    "        ! [branch9] branch9\n",
    "         * [branch10] branch10\n",
    "----------\n",
    "         * [branch10] branch10\n",
    "        +  [branch9] branch9\n",
    "       +   [branch8] branch8\n",
    "      +    [branch7] branch7\n",
    "     +     [branch6] branch6\n",
    "    +      [branch5] branch5\n",
    "   +       [branch4] branch4\n",
    "  +        [branch3] branch3\n",
    " +         [branch2] branch2\n",
    "+          [branch1] branch1\n",
    "+++++++++* [branch10^] initial\n",
);

const T3202_COLOR: &str = concat!(
    "\x1b[31m!\x1b[m [branch1] branch1\n",
    " \x1b[32m!\x1b[m [branch2] branch2\n",
    "  \x1b[33m!\x1b[m [branch3] branch3\n",
    "   \x1b[34m!\x1b[m [branch4] branch4\n",
    "    \x1b[35m!\x1b[m [branch5] branch5\n",
    "     \x1b[36m!\x1b[m [branch6] branch6\n",
    "      \x1b[1;31m!\x1b[m [branch7] branch7\n",
    "       \x1b[1;32m!\x1b[m [branch8] branch8\n",
    "        \x1b[1;33m!\x1b[m [branch9] branch9\n",
    "         \x1b[1;34m*\x1b[m [branch10] branch10\n",
    "----------\n",
    "         \x1b[1;34m*\x1b[m [branch10] branch10\n",
    "        \x1b[1;33m+\x1b[m  [branch9] branch9\n",
    "       \x1b[1;32m+\x1b[m   [branch8] branch8\n",
    "      \x1b[1;31m+\x1b[m    [branch7] branch7\n",
    "     \x1b[36m+\x1b[m     [branch6] branch6\n",
    "    \x1b[35m+\x1b[m      [branch5] branch5\n",
    "   \x1b[34m+\x1b[m       [branch4] branch4\n",
    "  \x1b[33m+\x1b[m        [branch3] branch3\n",
    " \x1b[32m+\x1b[m         [branch2] branch2\n",
    "\x1b[31m+\x1b[m          [branch1] branch1\n",
    "\x1b[31m+\x1b[m\x1b[32m+\x1b[m\x1b[33m+\x1b[m\x1b[34m+\x1b[m\x1b[35m+\x1b[m\x1b[36m+\x1b[m\x1b[1;31m+\x1b[m\x1b[1;32m+\x1b[m\x1b[1;33m+\x1b[m\x1b[1;34m*\x1b[m [branch10^] initial\n",
);

const T3202_LIST: &str = concat!(
    "  [branch1] branch1\n",
    "  [branch2] branch2\n",
    "  [branch3] branch3\n",
    "  [branch4] branch4\n",
    "  [branch5] branch5\n",
    "  [branch6] branch6\n",
    "  [branch7] branch7\n",
    "  [branch8] branch8\n",
    "  [branch9] branch9\n",
    "* [branch10] branch10\n",
);

fn setup_t3202_branches_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file_at_date(
        p,
        "initial.txt",
        "initial\n",
        "initial",
        "1700000000 +0000",
    );

    for (index, branch) in T3202_BRANCHES.iter().enumerate() {
        assert_cli_success(
            &run_libra_command(&["switch", "-c", branch, "main"], p),
            &format!("create {branch}"),
        );
        let date = format!("{} +0000", 1_700_000_001 + index);
        let path = format!("{branch}.txt");
        commit_file_at_date(p, &path, &format!("{branch}\n"), branch, &date);
        if index + 1 < T3202_BRANCHES.len() {
            assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
        }
    }

    repo
}

fn rev_parse_oid(repo: &Path, rev: &str) -> String {
    let out = run_libra_command(&["rev-parse", rev], repo);
    assert_cli_success(&out, &format!("rev-parse {rev}"));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup_divergent_branches_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    commit_file(p, "shared.txt", "c1\n", "common ancestor c1");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "create topic",
    );
    commit_file(p, "topic.txt", "t1\n", "topic commit t1");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    commit_file(p, "main.txt", "m2\n", "main commit m2");

    repo
}

#[test]
fn show_branch_t3202_matrix_and_color_are_byte_exact() {
    let repo = setup_t3202_branches_repo();
    let p = repo.path();

    let mut plain_args = vec!["show-branch"];
    plain_args.extend(T3202_BRANCHES);
    let plain = run_libra_command(&plain_args, p);
    assert_cli_success(&plain, "show-branch t3202 plain matrix");
    assert_eq!(plain.stderr.as_slice(), b"");
    assert_eq!(T3202_PLAIN.len(), 581);
    assert_eq!(plain.stdout.as_slice(), T3202_PLAIN.as_bytes());

    let mut color_args = vec!["show-branch", "--color=always"];
    color_args.extend(T3202_BRANCHES);
    let color = run_libra_command(&color_args, p);
    assert_cli_success(&color, "show-branch t3202 color matrix");
    assert_eq!(color.stderr.as_slice(), b"");
    assert_eq!(T3202_COLOR.len(), 845);
    assert_eq!(color.stdout.as_slice(), T3202_COLOR.as_bytes());
}

#[test]
fn show_branch_t3202_list_layout_is_byte_exact_and_uncolored() {
    let repo = setup_t3202_branches_repo();
    let p = repo.path();

    let mut list_args = vec!["show-branch", "--list"];
    list_args.extend(T3202_BRANCHES);
    let list = run_libra_command(&list_args, p);
    assert_cli_success(&list, "show-branch t3202 list");
    assert_eq!(list.stderr.as_slice(), b"");
    assert_eq!(T3202_LIST.len(), 202);
    assert_eq!(list.stdout.as_slice(), T3202_LIST.as_bytes());

    let mut color_args = vec!["show-branch", "--color=always", "--list"];
    color_args.extend(T3202_BRANCHES);
    let color = run_libra_command(&color_args, p);
    assert_cli_success(&color, "show-branch t3202 color list");
    assert_eq!(color.stderr.as_slice(), b"");
    assert_eq!(color.stdout, list.stdout);
    assert!(!color.stdout.contains(&0x1b));

    let current = run_libra_command(
        &["show-branch", "--color=always", "--list", "branch10"],
        p,
    );
    assert_cli_success(&current, "show-branch single current list");
    assert_eq!(current.stderr.as_slice(), b"");
    assert_eq!(current.stdout.as_slice(), b"* [branch10] branch10\n");

    let noncurrent = run_libra_command(&["show-branch", "--list", "branch1"], p);
    assert_cli_success(&noncurrent, "show-branch single noncurrent list");
    assert_eq!(noncurrent.stderr.as_slice(), b"");
    assert_eq!(noncurrent.stdout.as_slice(), b"  [branch1] branch1\n");

    let no_name = run_libra_command(
        &["show-branch", "--list", "--no-name", "branch10"],
        p,
    );
    assert_cli_success(&no_name, "show-branch list --no-name");
    assert_eq!(no_name.stderr.as_slice(), b"");
    assert_eq!(no_name.stdout, current.stdout);
}

#[test]
fn show_branch_empty_remotes_matches_git_diagnostic() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    for args in [
        &["show-branch", "--remotes"][..],
        &["show-branch", "--remotes", "--list"][..],
        &["show-branch", "--color=always", "--remotes"][..],
    ] {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &format!("show-branch empty remotes: {args:?}"));
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(out.stdout.as_slice(), b"");
        assert_eq!(out.stderr.as_slice(), b"No revs to be shown.\n");
    }

    let quiet = run_libra_command(&["--quiet", "show-branch", "--remotes"], p);
    assert_cli_success(&quiet, "show-branch quiet empty remotes");
    assert_eq!(quiet.stdout.as_slice(), b"");
    assert_eq!(quiet.stderr.as_slice(), b"");

    let json = run_libra_command(&["--json", "show-branch", "--remotes"], p);
    assert_cli_success(&json, "show-branch empty remotes JSON");
    assert_eq!(json.stderr.as_slice(), b"");
    let parsed = parse_json_stdout(&json);
    assert!(parsed["data"]["oids"].is_null());
    assert!(parsed["data"]["branches"].is_null());
    assert!(parsed["data"]["commits"].is_null());
}

#[test]
fn show_branch_default_matrix_more_and_list() {
    let repo = setup_divergent_branches_repo();
    let p = repo.path();

    let out = run_libra_command(&["show-branch"], p);
    assert_cli_success(&out, "show-branch default");
    let txt = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = txt.lines().collect();

    assert!(
        lines.len() >= 5,
        "expected legend, divider, and commits: {txt}"
    );
    assert_eq!(lines[0], "* [main] main commit m2");
    assert_eq!(lines[1], " ! [topic] topic commit t1");
    assert_eq!(lines[2], "--");
    assert!(txt.contains("main commit m2"), "{txt}");
    assert!(txt.contains("topic commit t1"), "{txt}");
    assert!(
        txt.contains("*+ [") && txt.contains("common ancestor c1"),
        "{txt}"
    );
    // Stops right at the merge base `common ancestor c1` when default `--more=0`.
    assert!(
        !txt.contains("base"),
        "must stop at common merge base by default: {txt}"
    );

    // `--more=1` walks 1 extra commit past the merge base (`base`).
    let more = run_libra_command(&["show-branch", "--more=1"], p);
    assert_cli_success(&more, "show-branch --more=1");
    assert!(String::from_utf8_lossy(&more.stdout).contains("base"));

    // `--list` and `--more=-1` suppress `--` and commit lines.
    for list_flag in ["--list", "--more=-1"] {
        let list_out = run_libra_command(&["show-branch", list_flag], p);
        assert_cli_success(&list_out, list_flag);
        let list_txt = String::from_utf8_lossy(&list_out.stdout);
        assert!(
            !list_txt.contains("--"),
            "{list_flag} must not print divider: {list_txt}"
        );
        assert!(
            !list_txt.contains("common ancestor c1"),
            "{list_flag} must not print commits: {list_txt}"
        );
    }
}

#[test]
fn show_branch_single_branch_sha1_name_no_name_and_topics() {
    let repo = setup_divergent_branches_repo();
    let p = repo.path();

    // Create third branch `t2` sharing `common ancestor c1`.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "t2", "main^"], p),
        "create t2 from c1",
    );
    commit_file(p, "t2.txt", "t2\n", "t2 commit");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");

    let single = run_libra_command(&["show-branch", "--more=1", "main"], p);
    assert_cli_success(&single, "single branch show-branch");
    let single_txt = String::from_utf8_lossy(&single.stdout);
    assert_eq!(
        single_txt,
        "[main] main commit m2\n[main^] common ancestor c1\n"
    );

    let sha1 = run_libra_command(&["show-branch", "--sha1-name", "main", "topic"], p);
    assert_cli_success(&sha1, "show-branch --sha1-name");
    let main_short = &rev_parse_oid(p, "main")[..7];
    assert!(String::from_utf8_lossy(&sha1.stdout).contains(&format!("[{main_short}]")));

    let no_name = run_libra_command(&["show-branch", "--no-name", "main", "topic"], p);
    assert_cli_success(&no_name, "show-branch --no-name");
    let no_name_after_div = String::from_utf8_lossy(&no_name.stdout)
        .split_once("--\n")
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_default();
    assert!(!no_name_after_div.contains('['), "{no_name_after_div}");

    // `--topics` skips commits reachable ONLY from first branch `main`.
    let topics = run_libra_command(&["show-branch", "--topics", "main", "topic", "t2"], p);
    assert_cli_success(&topics, "show-branch --topics");
    let topics_after_div = String::from_utf8_lossy(&topics.stdout)
        .split_once("---\n")
        .map(|(_, rest)| rest.to_string())
        .unwrap_or_default();
    assert!(
        !topics_after_div.contains("main commit m2"),
        "--topics must omit first-branch-only commit: {topics_after_div}"
    );
    assert!(
        topics_after_div.contains("topic commit t1"),
        "{topics_after_div}"
    );
    assert!(topics_after_div.contains("t2 commit"), "{topics_after_div}");
    assert!(
        topics_after_div.contains("common ancestor c1"),
        "{topics_after_div}"
    );
}

#[test]
fn show_branch_sparse_merge_base_independent_and_detached_current() {
    let repo = setup_divergent_branches_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "topic", "-m", "merge topic"], p),
        "merge topic into main",
    );
    commit_file(p, "after.txt", "after\n", "after merge");

    // Default (`!sparse`) hides merge commit reachable from only one listed tip (`main`).
    let default_merge = run_libra_command(&["show-branch", "main", "topic"], p);
    assert_cli_success(&default_merge, "show-branch default on merge");
    let dm_txt = String::from_utf8_lossy(&default_merge.stdout);
    assert!(
        !dm_txt.contains("merge topic"),
        "single-tip merge must be hidden without --sparse: {dm_txt}"
    );

    // `--sparse` reveals the merge commit marked with `-`.
    let sparse_merge = run_libra_command(&["show-branch", "--sparse", "main", "topic"], p);
    assert_cli_success(&sparse_merge, "show-branch --sparse");
    let sp_txt = String::from_utf8_lossy(&sparse_merge.stdout);
    assert!(
        sp_txt.contains("-  [main^] merge topic"),
        "expected merge '-' column: {sp_txt}"
    );

    // `--merge-base` prints full common ancestor OID; exits 1 for unrelated histories.
    let mb = run_libra_command(&["show-branch", "--merge-base", "main", "topic"], p);
    assert_cli_success(&mb, "show-branch --merge-base");
    let topic_oid = rev_parse_oid(p, "topic");
    assert_eq!(String::from_utf8_lossy(&mb.stdout).trim(), topic_oid);

    // `--independent` filters out ancestors reachable from another tip.
    let ind = run_libra_command(
        &["show-branch", "--independent", "main", "topic", "main~2"],
        p,
    );
    assert_cli_success(&ind, "show-branch --independent");
    let main_oid = rev_parse_oid(p, "main");
    let ind_lines: Vec<String> = String::from_utf8_lossy(&ind.stdout)
        .lines()
        .map(str::trim)
        .map(str::to_string)
        .collect();
    assert_eq!(ind_lines, vec![main_oid]);

    // Detached HEAD + `--current` appends `* [HEAD]`.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach"], p),
        "detach HEAD",
    );
    let detached = run_libra_command(&["show-branch", "--current", "main", "topic"], p);
    assert_cli_success(&detached, "show-branch --current detached");
    let det_txt = String::from_utf8_lossy(&detached.stdout);
    assert!(
        det_txt.contains("  * [HEAD]"),
        "expected * [HEAD] legend column: {det_txt}"
    );
}

#[test]
fn show_branch_reflog_color_and_json() {
    let repo = setup_divergent_branches_repo();
    let p = repo.path();

    let reflog = run_libra_command(&["show-branch", "-g2", "main"], p);
    assert_cli_success(&reflog, "show-branch -g2 main");
    let reflog_txt = String::from_utf8_lossy(&reflog.stdout);
    assert!(reflog_txt.contains("[main@{0}]"), "{reflog_txt}");
    assert!(reflog_txt.contains("[main@{1}]"), "{reflog_txt}");

    let single_reflog = run_libra_command(&["show-branch", "-g1", "main"], p);
    assert_cli_success(&single_reflog, "show-branch -g1 main");
    let single_reflog_txt = String::from_utf8_lossy(&single_reflog.stdout);
    assert!(
        single_reflog_txt.contains("[main@{0}] "),
        "single reflog commit line must render subject: {single_reflog_txt}"
    );
    let single_reflog_list = run_libra_command(&["show-branch", "--list", "-g1", "main"], p);
    assert_cli_success(&single_reflog_list, "show-branch --list -g1 main");
    let single_reflog_list_txt = String::from_utf8_lossy(&single_reflog_list.stdout);
    assert!(
        single_reflog_list_txt.contains("[main@{0}] (") && single_reflog_list_txt.contains(": "),
        "single reflog --list entry must retain reflog legend: {single_reflog_list_txt}"
    );
    let single_reflog_json = run_libra_command(&["--json", "show-branch", "-g1", "main"], p);
    assert_cli_success(&single_reflog_json, "show-branch --json -g1 main");
    let single_parsed = parse_json_stdout(&single_reflog_json);
    let single_legend = single_parsed["data"]["branches"][0]["legend"]
        .as_str()
        .expect("single branch legend");
    assert!(
        single_legend.starts_with('(')
            && single_legend.contains(") ")
            && single_legend.contains(": "),
        "single reflog JSON legend must retain reflog format: {single_legend}"
    );

    let offset_reflog = run_libra_command(&["--json", "show-branch", "-g1,1", "main"], p);
    assert_cli_success(&offset_reflog, "show-branch --json -g1,1 main");
    let offset_parsed = parse_json_stdout(&offset_reflog);
    assert_eq!(
        offset_parsed["data"]["branches"][0]["name"].as_str(),
        Some("main@{1}")
    );

    let huge_base = run_libra_command(&["show-branch", "-g1,10001", "main"], p);
    assert_eq!(huge_base.status.code(), Some(128));

    let color = run_libra_command(&["--color=always", "show-branch", "main", "topic"], p);
    assert_cli_success(&color, "show-branch --color=always");
    let color_txt = String::from_utf8_lossy(&color.stdout);
    assert!(color_txt.contains("\x1b[31m*\x1b[m"), "{color_txt}");
    assert!(color_txt.contains("\x1b[32m!\x1b[m"), "{color_txt}");

    let json_out = run_libra_command(&["--json", "show-branch", "main", "topic"], p);
    assert_cli_success(&json_out, "show-branch --json");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["data"]["branches"].as_array().map(Vec::len), Some(2));
    assert!(
        json["data"]["commits"]
            .as_array()
            .is_some_and(|c| !c.is_empty())
    );
}
