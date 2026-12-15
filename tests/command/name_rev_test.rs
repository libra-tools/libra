//! CLI-level tests for the `name-rev` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{collections::BTreeMap, fs, path::Path};

use tempfile::tempdir;

use super::*;

fn trimmed_stdout(args: &[&str], repo: &Path) -> String {
    libra_stdout(args, repo).trim().to_string()
}

fn head_oid(repo: &Path) -> String {
    trimmed_stdout(&["rev-parse", "HEAD"], repo)
}

fn current_branch(repo: &Path) -> String {
    trimmed_stdout(&["symbolic-ref", "--short", "HEAD"], repo)
}

fn commit_file(repo: &Path, filename: &str, content: &str, message: &str) -> String {
    fs::write(repo.join(filename), content).expect("write commit file");
    assert_cli_success(
        &run_libra_command(&["add", filename], repo),
        &format!("add {filename}"),
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-verify"], repo),
        &format!("commit {message}"),
    );
    head_oid(repo)
}

fn commit_file_at(
    repo: &Path,
    filename: &str,
    content: &str,
    message: &str,
    unix_ts: u64,
) -> String {
    fs::write(repo.join(filename), content).expect("write dated commit file");
    assert_cli_success(
        &run_libra_command(&["add", filename], repo),
        &format!("add dated {filename}"),
    );
    let ts_str = format!("@{unix_ts} +0000");
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", message, "--no-verify"],
            repo,
            &[
                ("GIT_AUTHOR_DATE", &ts_str),
                ("GIT_COMMITTER_DATE", &ts_str),
            ],
        ),
        &format!("commit dated {message}"),
    );
    head_oid(repo)
}

fn name_rev_stdout(args: &[&str], repo: &Path) -> String {
    let mut full_args = Vec::with_capacity(args.len() + 1);
    full_args.push("name-rev");
    full_args.extend_from_slice(args);
    trimmed_stdout(&full_args, repo)
}

fn parse_oid_name_lines(stdout: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (oid, name) = line
            .split_once(' ')
            .unwrap_or_else(|| panic!("expected `<oid> <name>` line, got: {line:?}"));
        map.insert(oid.to_string(), name.to_string());
    }
    map
}

#[test]
fn test_name_rev_help_surfaces_examples_and_flags() {
    let dir = tempdir().expect("tempdir for name-rev --help");
    let output = run_libra_command(&["name-rev", "--help"], dir.path());
    assert_cli_success(&output, "name-rev --help should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "help output should include EXAMPLES banner:\n{stdout}"
    );
    for expected in [
        "libra name-rev HEAD",
        "--name-only",
        "--tags",
        "--refs",
        "--exclude",
        "--all",
        "--stdin",
        "--annotate-stdin",
        "--undefined",
        "--no-undefined",
        "--always",
        "--peel-tag",
    ] {
        assert!(
            stdout.contains(expected),
            "help output missing `{expected}`:\n{stdout}"
        );
    }
}

#[test]
fn test_name_rev_outside_repo_fails_fatal() {
    let dir = tempdir().expect("tempdir outside repo");
    let output = run_libra_command(&["name-rev", "HEAD"], dir.path());
    assert!(
        !output.status.success(),
        "name-rev outside a repository must fail"
    );
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001");
}

#[test]
fn test_name_rev_zero_args_succeeds_empty_and_json_empty() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let plain = run_libra_command(&["name-rev"], p);
    assert_cli_success(&plain, "name-rev with 0 positional args should succeed");
    assert_eq!(String::from_utf8_lossy(&plain.stdout), "");

    let json_out = run_libra_command(&["--json", "name-rev"], p);
    assert_cli_success(&json_out, "--json name-rev with 0 args should succeed");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "name-rev");
    assert_eq!(json["data"]["mode"], "revs");
    assert_eq!(
        json["data"]["entries"]
            .as_array()
            .expect("entries array")
            .len(),
        0
    );
}

#[test]
fn test_name_rev_basic_branches_merges_and_name_only() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    let c2 = commit_file(p, "main_f2.txt", "c2\n", "c2 on main");

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", &c1], p),
        "checkout side branch",
    );
    let s1 = commit_file(p, "side_f1.txt", "s1\n", "s1 on side");
    let s2 = commit_file(p, "side_f2.txt", "s2\n", "s2 on side");

    assert_cli_success(
        &run_libra_command(&["switch", &main_branch], p),
        "switch back to main",
    );
    assert_cli_success(&run_libra_command(&["merge", "side"], p), "merge side");
    let m1 = head_oid(p);

    // While `side` still exists, `s2` resolves to `side` (distance 0 < 65535).
    assert_eq!(
        name_rev_stdout(&[&s2], p),
        format!("{s2} side"),
        "tip of side branch should name via side while ref exists"
    );

    // After removing `side`, second-parent traversal names `s2` and `s1` via main^2*.
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "side"], p),
        "delete merged side branch",
    );

    let out = name_rev_stdout(&["HEAD", &m1, &c2, &c1, &s2, &s1], p);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines,
        vec![
            format!("HEAD {main_branch}"),
            format!("{m1} {main_branch}"),
            format!("{c2} {main_branch}~1"),
            format!("{c1} {main_branch}~2"),
            format!("{s2} {main_branch}^2"),
            format!("{s1} {main_branch}^2~1"),
        ]
    );

    let name_only = name_rev_stdout(&["--name-only", "HEAD", &c1, &s1], p);
    assert_eq!(
        name_only.lines().collect::<Vec<_>>(),
        vec![
            main_branch.clone(),
            format!("{main_branch}~2"),
            format!("{main_branch}^2~1"),
        ]
    );

    // Detached HEAD must never contribute `HEAD` as a naming ref.
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &m1], p),
        "detach HEAD at m1",
    );
    let detached_only = commit_file(p, "detached.txt", "d\n", "detached commit");
    assert_eq!(
        name_rev_stdout(&[&detached_only], p),
        format!("{detached_only} undefined")
    );
    assert_eq!(
        name_rev_stdout(&["--name-only", &c1], p),
        format!("{main_branch}~2")
    );

    // Verify JSON output preserves input specs, resolved commits, names, and display lines.
    let json_out = run_libra_command(
        &["--json", "name-rev", "--name-only", &c2, &detached_only],
        p,
    );
    assert_cli_success(&json_out, "--json name-rev");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "name-rev");
    assert_eq!(json["data"]["mode"], "revs");
    assert_eq!(json["data"]["name_only"], true);
    assert_eq!(json["data"]["tags_only"], false);
    let entries = json["data"]["entries"].as_array().expect("json entries");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["input"], c2);
    assert_eq!(entries[0]["resolved_commit"], c2);
    assert_eq!(entries[0]["name"], format!("{main_branch}~1"));
    assert_eq!(entries[0]["display"], format!("{main_branch}~1"));
    assert_eq!(entries[1]["input"], detached_only);
    assert_eq!(entries[1]["resolved_commit"], detached_only);
    assert!(entries[1]["name"].is_null());
    assert_eq!(entries[1]["display"], "undefined");
}

#[test]
fn test_name_rev_tags_lightweight_annotated_nested_and_namespaces() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    let c2 = commit_file(p, "f2.txt", "two\n", "c2");

    // Lightweight tag on c1: direct commit ref uses `tags/v-lw` without `^0`.
    assert_cli_success(
        &run_libra_command(&["tag", "v-lw", &c1], p),
        "create lightweight tag v-lw",
    );
    // Annotated tag on c2 (same commit as `main`): tag priority beats branch and gets `^0`.
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "Release v-ann", "v-ann", &c2], p),
        "create annotated tag v-ann",
    );
    let v_ann_tag_oid = trimmed_stdout(&["rev-parse", "refs/tags/v-ann"], p);

    assert_eq!(name_rev_stdout(&[&c1], p), format!("{c1} tags/v-lw"));
    assert_eq!(name_rev_stdout(&["--tags", "--name-only", &c1], p), "v-lw");
    assert_eq!(
        name_rev_stdout(&["--tags", &c1], p),
        format!("{c1} tags/v-lw")
    );
    assert_eq!(name_rev_stdout(&[&c2], p), format!("{c2} tags/v-ann^0"));
    assert_eq!(
        name_rev_stdout(&[&v_ann_tag_oid], p),
        format!("{v_ann_tag_oid} tags/v-ann")
    );
    assert_eq!(
        name_rev_stdout(&["--peel-tag", "--name-only", &c2], p),
        "tags/v-ann^0"
    );
    assert_eq!(
        name_rev_stdout(
            &["--no-peel-tag", "--peel-tag", "--tags", "--name-only", &c2],
            p
        ),
        "v-ann^0"
    );

    // Nested tag pointing to annotated tag OID, then drop the inner ref.
    assert_cli_success(
        &run_libra_command(&["tag", "v-nested", &v_ann_tag_oid], p),
        "create nested tag v-nested",
    );
    let v_nested_oid = trimmed_stdout(&["rev-parse", "refs/tags/v-nested"], p);
    assert_eq!(v_nested_oid, v_ann_tag_oid);
    assert_cli_success(
        &run_libra_command(&["tag", "-d", "v-ann"], p),
        "delete inner tag ref v-ann",
    );
    assert_eq!(name_rev_stdout(&[&c2], p), format!("{c2} tags/v-nested^0"));
    assert_eq!(
        name_rev_stdout(&[&v_ann_tag_oid], p),
        format!("{v_ann_tag_oid} tags/v-nested")
    );

    // Non-commit tag object (pointing to a tree/blob) is directly named by OID without breaking commit walk.
    let non_commit_tag_oid = create_non_commit_tag_object(p);
    assert_cli_success(
        &run_libra_command(
            &[
                "update-ref",
                "refs/tags/non-commit-tag",
                &non_commit_tag_oid,
            ],
            p,
        ),
        "point refs/tags/non-commit-tag at non-commit tag object",
    );
    assert_eq!(
        name_rev_stdout(&[&non_commit_tag_oid], p),
        format!("{non_commit_tag_oid} tags/non-commit-tag")
    );

    // Remote and custom ref namespaces on detached commit c3.
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &c2], p),
        "detach at c2",
    );
    let c3 = commit_file(p, "f3.txt", "three\n", "c3");
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/topic", &c3], p),
        "create remote ref",
    );
    assert_eq!(
        name_rev_stdout(&[&c3], p),
        format!("{c3} remotes/origin/topic")
    );

    let c4 = commit_file(p, "f4.txt", "four\n", "c4");
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/original/saved", &c4], p),
        "create custom namespace ref",
    );
    assert_eq!(name_rev_stdout(&[&c4], p), format!("{c4} original/saved"));
    // Custom namespace ref is filtered out when `--tags` is given.
    assert_eq!(
        name_rev_stdout(&["--tags", &c4], p),
        format!("{c4} undefined")
    );

    // Explicitly switch back to main and assert main still resolves cleanly.
    assert_cli_success(
        &run_libra_command(&["switch", &main_branch], p),
        "switch main",
    );
}

#[test]
fn test_name_rev_refs_exclude_prefix_stripping_and_no_overrides() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let c1 = head_oid(p);
    let c2 = commit_file(p, "r2.txt", "r2\n", "c2");

    assert_cli_success(
        &run_libra_command(&["tag", "sub/v1", &c1], p),
        "create tag sub/v1",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/dev", &c2], p),
        "create remote ref",
    );

    // Matching inside `refs/tags/` strips `tags/` prefix (`sub/v1`), whereas `refs/tags/*` keeps it.
    assert_eq!(
        name_rev_stdout(&["--refs=tags/*", "--name-only", &c1], p),
        "sub/v1"
    );
    assert_eq!(
        name_rev_stdout(&["--refs=sub/v1", "--name-only", &c1], p),
        "sub/v1"
    );
    assert_eq!(
        name_rev_stdout(&["--refs=refs/tags/*", "--name-only", &c1], p),
        "tags/sub/v1"
    );

    // Matching inside `refs/remotes/` strips `remotes/` prefix (`origin/dev`).
    assert_eq!(
        name_rev_stdout(&["--refs=origin/*", "--name-only", &c2], p),
        "origin/dev"
    );

    // Multiple `--refs` patterns combine with OR semantics; `--no-refs` clears prior patterns.
    let multi = name_rev_stdout(
        &[
            "--refs=tags/sub/*",
            "--refs=origin/*",
            "--name-only",
            &c1,
            &c2,
        ],
        p,
    );
    assert_eq!(
        multi.lines().collect::<Vec<_>>(),
        vec!["sub/v1", "origin/dev"]
    );

    assert_eq!(
        name_rev_stdout(&["--refs=tags/sub/*", "--no-refs", &c2], p),
        format!("{c2} {}", current_branch(p))
    );

    // `--exclude` takes precedence over `--refs`, and `--no-exclude` clears prior excludes.
    assert_eq!(
        name_rev_stdout(&["--refs=*", "--exclude=sub/*", "--exclude=tags/*", &c1], p),
        format!("{c1} {}~1", current_branch(p))
    );
    assert_eq!(
        name_rev_stdout(&["--exclude=*", "--no-exclude", &c1], p),
        format!("{c1} tags/sub/v1")
    );
}

#[test]
fn test_name_rev_all_mode_and_mutual_exclusions() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    let c2 = commit_file(p, "a2.txt", "a2\n", "c2");
    assert_cli_success(&run_libra_command(&["tag", "v1", &c1], p), "tag v1");

    // Detached unreachable commit must NOT appear in `--all`.
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &c2], p),
        "detach at c2",
    );
    let unreachable = commit_file(p, "unreachable.txt", "u\n", "unreachable");

    let all_out = name_rev_stdout(&["--all"], p);
    let mapped = parse_oid_name_lines(&all_out);
    assert_eq!(
        mapped.len(),
        2,
        "expected 2 reachable commits, got:\n{all_out}"
    );
    assert_eq!(mapped.get(&c1).map(String::as_str), Some("tags/v1"));
    assert_eq!(
        mapped.get(&c2).map(String::as_str),
        Some(main_branch.as_str())
    );
    assert!(!mapped.contains_key(&unreachable));

    let all_name_only = name_rev_stdout(&["--all", "--name-only"], p);
    let names: Vec<&str> = all_name_only.lines().collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"tags/v1"));
    assert!(names.contains(&main_branch.as_str()));

    let all_tags = name_rev_stdout(&["--all", "--tags"], p);
    let tag_map = parse_oid_name_lines(&all_tags);
    assert_eq!(tag_map.len(), 1);
    assert_eq!(tag_map.get(&c1).map(String::as_str), Some("tags/v1"));

    let json_all = run_libra_command(&["--json", "name-rev", "--all"], p);
    assert_cli_success(&json_all, "--json name-rev --all");
    let json = parse_json_stdout(&json_all);
    assert_eq!(json["data"]["mode"], "all");
    assert_eq!(
        json["data"]["entries"]
            .as_array()
            .expect("entries array")
            .len(),
        2
    );

    // Mutually exclusive mode combinations fail with exit 129 (`LBR-CLI-002`).
    for bad_args in [
        vec!["name-rev", "--all", "HEAD"],
        vec!["name-rev", "--all", "--stdin"],
        vec!["name-rev", "--stdin", "HEAD"],
    ] {
        let out = run_libra_command(&bad_args, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "expected exit 129 for {bad_args:?}"
        );
        let (_human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
    }
}

#[test]
fn test_name_rev_stdin_and_annotate_stdin() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    let c2 = commit_file(p, "st2.txt", "st2\n", "c2");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "v1", "v1", &c1], p),
        "annotated tag v1",
    );
    let v1_tag_oid = trimmed_stdout(&["rev-parse", "refs/tags/v1"], p);
    let tree_oid = trimmed_stdout(&["rev-parse", "HEAD^{tree}"], p);

    // Unnamed detached commit must remain untouched in stdin mode even under --no-undefined --always.
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &c2], p),
        "detach at c2",
    );
    let unnamed = commit_file(p, "un.txt", "un\n", "unnamed");
    let short_c1 = &c1[..8];
    let upper_c2 = c2.to_ascii_uppercase();
    let overlong = format!("{c1}0");

    let input = format!(
        "commit {c2} base={c1} tag={v1_tag_oid} tree={tree_oid} short={short_c1} upper={upper_c2} over={overlong} un={unnamed}\n"
    );

    let stdin_out = run_libra_command_with_stdin(&["name-rev", "--stdin"], p, &input);
    assert_cli_success(&stdin_out, "name-rev --stdin");
    let expected = format!(
        "commit {c2} ({main_branch}) base={c1} (tags/v1^0) tag={v1_tag_oid} (tags/v1) tree={tree_oid} short={short_c1} upper={upper_c2} over={overlong} un={unnamed}\n"
    );
    assert_eq!(String::from_utf8_lossy(&stdin_out.stdout), expected);

    // `--annotate-stdin` with `--no-undefined --always` still leaves unnamed OIDs untouched.
    let no_undef_stdin = run_libra_command_with_stdin(
        &["name-rev", "--annotate-stdin", "--no-undefined", "--always"],
        p,
        &input,
    );
    assert_cli_success(&no_undef_stdin, "--annotate-stdin --no-undefined --always");
    assert_eq!(String::from_utf8_lossy(&no_undef_stdin.stdout), expected);

    // `--name-only --annotate-stdin` replaces OIDs directly with names.
    let name_only_stdin =
        run_libra_command_with_stdin(&["name-rev", "--annotate-stdin", "--name-only"], p, &input);
    assert_cli_success(&name_only_stdin, "--annotate-stdin --name-only");
    let expected_name_only = format!(
        "commit {main_branch} base=tags/v1^0 tag=tags/v1 tree={tree_oid} short={short_c1} upper={upper_c2} over={overlong} un={unnamed}\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&name_only_stdin.stdout),
        expected_name_only
    );

    // `--json --stdin` emits `mode: "stdin"`, deduplicated `entries`, and `annotated_text`.
    let json_stdin = run_libra_command_with_stdin(
        &["--json", "name-rev", "--annotate-stdin"],
        p,
        &format!("first {c2} again {c2}\n"),
    );
    assert_cli_success(&json_stdin, "--json name-rev --annotate-stdin");
    let json = parse_json_stdout(&json_stdin);
    assert_eq!(json["data"]["mode"], "stdin");
    assert_eq!(
        json["data"]["annotated_text"],
        format!("first {c2} ({main_branch}) again {c2} ({main_branch})\n")
    );
    assert_eq!(
        json["data"]["entries"]
            .as_array()
            .expect("stdin entries")
            .len(),
        1
    );

    // `--stdin --no-stdin` cancels stdin mode cleanly (last-one-wins).
    let overridden = name_rev_stdout(&["--stdin", "--no-stdin", &c2], p);
    assert_eq!(overridden, format!("{c2} {main_branch}"));
}

#[test]
fn test_name_rev_undefined_always_abbrev_and_invalid_targets() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let c1 = head_oid(p);
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &c1], p),
        "detach at c1",
    );
    let unnamed = commit_file(p, "detached_u.txt", "u\n", "unnamed commit");
    let tree_oid = trimmed_stdout(&["rev-parse", "HEAD^{tree}"], p);

    // Default `--undefined` precedes `--always` (matching Git).
    assert_eq!(
        name_rev_stdout(&[&unnamed], p),
        format!("{unnamed} undefined")
    );
    assert_eq!(
        name_rev_stdout(&["--always", &unnamed], p),
        format!("{unnamed} undefined")
    );
    assert_eq!(
        name_rev_stdout(&["--no-undefined", "--undefined", &unnamed], p),
        format!("{unnamed} undefined")
    );

    // `--no-undefined` alone fails with `LBR-REPO-003`.
    let fail = run_libra_command(&["name-rev", "--no-undefined", &unnamed], p);
    assert!(
        !fail.status.success(),
        "--no-undefined must fail for unnamed"
    );
    let (_human, report) = parse_cli_error_stderr(&fail.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");

    // `--no-undefined --always` falls back to unique abbreviated OID (default 7, or `core.abbrev`).
    let always_default =
        name_rev_stdout(&["--no-undefined", "--always", "--name-only", &unnamed], p);
    assert_eq!(always_default.len(), 7);
    assert!(unnamed.starts_with(&always_default));

    // `--no-undefined --always --no-always` cancels `--always` and fails.
    let cancelled_always = run_libra_command(
        &[
            "name-rev",
            "--no-undefined",
            "--always",
            "--no-always",
            &unnamed,
        ],
        p,
    );
    assert!(!cancelled_always.status.success());

    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.abbrev", "10"], p),
        "set core.abbrev=10",
    );
    let always_10 = name_rev_stdout(&["--no-undefined", "--always", "--name-only", &unnamed], p);
    assert_eq!(always_10.len(), 10);
    assert!(unnamed.starts_with(&always_10));

    // Non-commit object IDs (trees/blobs) behave as unnamed targets.
    assert_eq!(
        name_rev_stdout(&[&tree_oid], p),
        format!("{tree_oid} undefined")
    );
    assert!(
        !run_libra_command(&["name-rev", "--no-undefined", &tree_oid], p)
            .status
            .success()
    );

    // Invalid revision fails with exit 129 (`LBR-CLI-003`).
    let bad_rev = run_libra_command(&["name-rev", "definitely-not-a-ref-or-oid"], p);
    assert_eq!(bad_rev.status.code(), Some(129));
    let (_human, bad_report) = parse_cli_error_stderr(&bad_rev.stderr);
    assert_eq!(bad_report.error_code, "LBR-CLI-003");
}

#[test]
fn test_name_rev_non_monotonic_timestamps_tc1038() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);

    // Build deliberately skewed timestamps:
    //   c1 (ts=3_000_000_000) -> c2 (ts=2_900_000_000)
    //                         \-> s1 (ts=2_800_000_000)
    // Merge into main (`m1` uses wall clock < 2030, strictly older than ancestors), then
    // advance `main` to `c3` with timestamp 10_000 (far earlier than all ancestors!).
    let c1 = commit_file_at(p, "sk1.txt", "1\n", "skewed root", 3_000_000_000);
    let c2 = commit_file_at(p, "sk2.txt", "2\n", "skewed c2", 2_900_000_000);

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", &c1], p),
        "branch side from c1",
    );
    let s1 = commit_file_at(p, "sk_side.txt", "s\n", "skewed s1", 2_800_000_000);

    assert_cli_success(
        &run_libra_command(&["switch", &main_branch], p),
        "switch main",
    );
    assert_cli_success(&run_libra_command(&["merge", "side"], p), "merge side");
    let m1 = head_oid(p);
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "side"], p),
        "drop side",
    );

    let c3 = commit_file_at(p, "sk3.txt", "3\n", "very early tip", 10_000);

    let without_cg = name_rev_stdout(&[&c3, &m1, &c2, &c1, &s1], p);
    assert_eq!(
        without_cg.lines().collect::<Vec<_>>(),
        vec![
            format!("{c3} {main_branch}"),
            format!("{m1} {main_branch}~1"),
            format!("{c2} {main_branch}~2"),
            format!("{c1} {main_branch}~3"),
            format!("{s1} {main_branch}~1^2"),
        ]
    );

    // Enabling commit-graph on the same skewed-timestamp DAG must produce identical names.
    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.commitGraph", "true"], p),
        "enable core.commitGraph",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "write", "--reachable"], p),
        "write commit-graph for skewed repo",
    );
    let with_cg = name_rev_stdout(&[&c3, &m1, &c2, &c1, &s1], p);
    assert_eq!(with_cg, without_cg);
}

#[test]
fn test_name_rev_commit_graph_enabled_split_stale_and_corrupt_tc1039() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    let c2 = commit_file(p, "cg2.txt", "2\n", "cg2");

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", &c1], p),
        "branch side",
    );
    let s1 = commit_file(p, "cgs1.txt", "s1\n", "s1");
    assert_cli_success(
        &run_libra_command(&["switch", &main_branch], p),
        "switch main",
    );
    assert_cli_success(&run_libra_command(&["merge", "side"], p), "merge side");
    let m1 = head_oid(p);
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "side"], p),
        "drop side",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1", &c1], p), "tag v1");

    let baseline_all = name_rev_stdout(&["--all"], p);
    let baseline_revs = name_rev_stdout(&[&m1, &c2, &c1, &s1], p);

    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.commitGraph", "true"], p),
        "enable core.commitGraph",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--no-progress"],
            p,
        ),
        "write single commit-graph",
    );
    let single_cg = p.join(".libra/objects/info/commit-graph");
    assert!(single_cg.is_file(), "single commit-graph must exist");

    assert_eq!(name_rev_stdout(&["--all"], p), baseline_all);
    assert_eq!(name_rev_stdout(&[&m1, &c2, &c1, &s1], p), baseline_revs);

    // Stale commit-graph fallback: add c_stale without updating commit-graph.
    let c_stale = commit_file(p, "cg_stale.txt", "stale\n", "stale commit");
    assert_eq!(
        name_rev_stdout(&[&c_stale, &s1], p),
        format!("{c_stale} {main_branch}\n{s1} {main_branch}~1^2")
    );

    // Corrupt single commit-graph -> emits diagnostic error and falls back cleanly.
    let mut raw = fs::read(&single_cg).expect("read single commit-graph");
    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    fs::write(&single_cg, &raw).expect("corrupt single commit-graph");

    let corrupt_out = run_libra_command(&["name-rev", &c_stale, &s1], p);
    assert_cli_success(
        &corrupt_out,
        "corrupt commit-graph must fall back gracefully",
    );
    assert_eq!(
        String::from_utf8_lossy(&corrupt_out.stdout).trim(),
        format!("{c_stale} {main_branch}\n{s1} {main_branch}~1^2")
    );
    let corrupt_stderr = String::from_utf8_lossy(&corrupt_out.stderr);
    assert!(
        corrupt_stderr.contains("ignoring invalid commit-graph"),
        "expected invalid commit-graph diagnostic on stderr, got:\n{corrupt_stderr}"
    );

    // Switch to split-chain commit-graph (`--split=replace` + commit + `--split=no-merge`).
    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--split=replace"],
            p,
        ),
        "write split commit-graph layer 1",
    );
    let c_split = commit_file(p, "cg_split.txt", "split\n", "split layer 2");
    assert_cli_success(
        &run_libra_command(
            &["commit-graph", "write", "--reachable", "--split=no-merge"],
            p,
        ),
        "write split commit-graph layer 2",
    );
    let chain_path = p.join(".libra/objects/info/commit-graphs/commit-graph-chain");
    assert!(chain_path.is_file(), "commit-graph-chain must exist");

    assert_eq!(
        name_rev_stdout(&[&c_split, &s1], p),
        format!("{c_split} {main_branch}\n{s1} {main_branch}~2^2")
    );

    // Invalid boolean value for `core.commitGraph` must fail closed (exit 128).
    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.commitGraph", "not-a-bool"], p),
        "set invalid core.commitGraph",
    );
    let bad_cfg = run_libra_command(&["name-rev", "HEAD"], p);
    assert_eq!(bad_cfg.status.code(), Some(128));
    let (_human, bad_report) = parse_cli_error_stderr(&bad_cfg.stderr);
    assert_eq!(bad_report.error_code, "LBR-CLI-002");
}

#[test]
fn test_name_rev_sha256_repository() {
    let repo = create_committed_repo_with_format("sha256");
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    assert_eq!(c1.len(), 64, "sha256 OID must be 64 hex chars");
    let c2 = commit_file(p, "s2.txt", "sha256-2\n", "second sha256");
    assert_cli_success(&run_libra_command(&["tag", "v256", &c1], p), "sha256 tag");

    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &c2], p),
        "detach sha256",
    );
    let unnamed = commit_file(p, "s_un.txt", "un\n", "unnamed sha256");

    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.commitGraph", "true"], p),
        "enable commitGraph sha256",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "write", "--reachable"], p),
        "write sha256 commit-graph",
    );

    assert_eq!(name_rev_stdout(&[&c1], p), format!("{c1} tags/v256"));
    assert_eq!(name_rev_stdout(&[&c2], p), format!("{c2} {main_branch}"));

    let abbrev = name_rev_stdout(&["--no-undefined", "--always", "--name-only", &unnamed], p);
    assert_eq!(abbrev.len(), 7);
    assert!(unnamed.starts_with(&abbrev));

    let stdin_in = format!("ref {c1} cur {c2} miss {unnamed}\n");
    let stdin_out = run_libra_command_with_stdin(&["name-rev", "--annotate-stdin"], p, &stdin_in);
    assert_cli_success(&stdin_out, "sha256 --annotate-stdin");
    assert_eq!(
        String::from_utf8_lossy(&stdin_out.stdout),
        format!("ref {c1} (tags/v256) cur {c2} ({main_branch}) miss {unnamed}\n")
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn test_name_rev_sqlite_backend() {
    let repo = create_committed_sqlite_repo_via_cli();
    let p = repo.path();
    let main_branch = current_branch(p);
    let c1 = head_oid(p);
    let c2 = commit_file(p, "sq2.txt", "2\n", "sq2");

    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "v1", "v1", &c1], p),
        "sqlite annotated tag",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", &c2], p),
        "sqlite remote ref",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &c2], p),
        "sqlite detach",
    );
    let unnamed = commit_file(p, "squ.txt", "u\n", "sqlite unnamed");

    assert_cli_success(
        &run_libra_command(&["config", "--local", "core.commitGraph", "true"], p),
        "sqlite enable core.commitGraph",
    );
    assert_cli_success(
        &run_libra_command(&["commit-graph", "write", "--reachable"], p),
        "sqlite write commit-graph",
    );

    assert_eq!(name_rev_stdout(&[&c1], p), format!("{c1} tags/v1^0"));
    assert_eq!(name_rev_stdout(&[&c2], p), format!("{c2} {main_branch}"));
    assert_eq!(
        name_rev_stdout(&["--refs=origin/*", "--name-only", &c2], p),
        "origin/main"
    );
    assert_eq!(
        name_rev_stdout(&["--exclude=main", &c2], p),
        format!("{c2} undefined")
    );
    assert_eq!(
        name_rev_stdout(&["--exclude=heads/main", &c2], p),
        format!("{c2} remotes/origin/main")
    );
    assert_eq!(
        name_rev_stdout(&["--tags", &c2], p),
        format!("{c2} undefined")
    );

    let abbrev = name_rev_stdout(&["--no-undefined", "--always", "--name-only", &unnamed], p);
    assert_eq!(abbrev.len(), 7);
    assert!(unnamed.starts_with(&abbrev));

    let all_out = name_rev_stdout(&["--all"], p);
    let all_map = parse_oid_name_lines(&all_out);
    assert_eq!(all_map.len(), 2);
    assert_eq!(all_map.get(&c1).map(String::as_str), Some("tags/v1^0"));
    assert_eq!(
        all_map.get(&c2).map(String::as_str),
        Some(main_branch.as_str())
    );

    let stdin_out = run_libra_command_with_stdin(
        &["name-rev", "--annotate-stdin"],
        p,
        &format!("hit {c1} branch {c2}\n"),
    );
    assert_cli_success(&stdin_out, "sqlite --annotate-stdin");
    assert_eq!(
        String::from_utf8_lossy(&stdin_out.stdout),
        format!("hit {c1} (tags/v1^0) branch {c2} ({main_branch})\n")
    );

    let json_out = run_libra_command(&["--json", "name-rev", &c1, &c2], p);
    assert_cli_success(&json_out, "sqlite --json name-rev");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "name-rev");
    assert_eq!(
        json["data"]["entries"].as_array().expect("entries").len(),
        2
    );
}

#[test]
fn test_name_rev_propagates_corrupt_object_errors_instead_of_ignoring() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let c1 = head_oid(p);
    let c2 = commit_file(p, "extra.txt", "extra\n", "second commit");
    let obj_path = p.join(".libra/objects").join(&c2[..2]).join(&c2[2..]);
    assert!(
        obj_path.is_file(),
        "expected loose commit object at {}",
        obj_path.display()
    );
    // Overwrite loose commit `c2` with invalid bytes so object-type probing fails with corruption.
    let mut perms = fs::metadata(&obj_path).expect("stat obj").permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&obj_path, perms).expect("chmod writable");
    fs::write(&obj_path, b"corrupt-object-payload").expect("corrupt loose object");

    // 1. `--all` must fail instead of silently dropping refs pointing to a corrupt object.
    let all_out = run_libra_command(&["name-rev", "--all"], p);
    assert!(
        !all_out.status.success(),
        "name-rev --all must fail when ref target object is corrupt: stdout={}, stderr={}",
        String::from_utf8_lossy(&all_out.stdout),
        String::from_utf8_lossy(&all_out.stderr)
    );

    // 2. `--stdin` must fail when encountering a corrupt object OID.
    let stdin_corrupt =
        run_libra_command_with_stdin(&["name-rev", "--stdin"], p, &format!("commit {c2}\n"));
    assert!(
        !stdin_corrupt.status.success(),
        "name-rev --stdin must fail on corrupt object OID: stdout={}, stderr={}",
        String::from_utf8_lossy(&stdin_corrupt.stdout),
        String::from_utf8_lossy(&stdin_corrupt.stderr)
    );

    // 3. Control: `--stdin` on a non-existent (all-zero) OID pointing to no ref succeeds unannotated
    //    when checked against a healthy branch (`c1` via `stable` tag).
    assert_cli_success(&run_libra_command(&["tag", "v1", &c1], p), "tag v1");
    let missing_oid = "0".repeat(c1.len());
    let stdin_missing = run_libra_command_with_stdin(
        &["name-rev", "--tags", "--stdin"],
        p,
        &format!("hit {c1} miss {missing_oid}\n"),
    );
    assert_cli_success(
        &stdin_missing,
        "name-rev --tags --stdin must ignore non-existent OID",
    );
    assert_eq!(
        String::from_utf8_lossy(&stdin_missing.stdout),
        format!("hit {c1} (tags/v1) miss {missing_oid}\n")
    );
}
