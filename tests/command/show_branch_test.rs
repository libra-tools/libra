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
