//! Integration tests for `ls-files`.
//!
//! **Layer:** L1 — deterministic local repositories, no network.

use std::{fs, process::Output};

use super::*;

fn setup_ls_files_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    fs::create_dir_all(repo.path().join("tracked-dir")).expect("create tracked dir");
    fs::create_dir_all(repo.path().join("中文目录")).expect("create chinese tracked dir");
    fs::create_dir_all(repo.path().join("others-dir")).expect("create untracked dir");

    fs::write(
        repo.path().join(".libraignore"),
        "ignored.tmp\nothers-dir/*.tmp\n",
    )
    .expect("write ignore file");
    fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write tracked file");
    fs::write(repo.path().join("delete.txt"), "delete me\n").expect("write delete fixture");
    fs::write(repo.path().join("tracked-dir").join("alpha.txt"), "alpha\n")
        .expect("write tracked dir alpha");
    fs::write(repo.path().join("tracked-dir").join("bravo.txt"), "bravo\n")
        .expect("write tracked dir bravo");
    fs::write(repo.path().join("中文目录").join("条目.txt"), "unicode\n")
        .expect("write chinese tracked file");
    fs::write(repo.path().join("special [name].txt"), "special\n")
        .expect("write special tracked file");

    let add = run_libra_command(
        &[
            "add",
            ".libraignore",
            "tracked.txt",
            "delete.txt",
            "tracked-dir",
            "中文目录",
            "special [name].txt",
        ],
        repo.path(),
    );
    assert_cli_success(&add, "failed to add ls-files fixture files");

    let commit = run_libra_command(
        &["commit", "-m", "ls-files fixture", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit, "failed to commit ls-files fixture");

    fs::write(repo.path().join("tracked.txt"), "tracked and modified\n")
        .expect("modify tracked file");
    fs::remove_file(repo.path().join("delete.txt")).expect("delete tracked file");
    fs::write(repo.path().join("untracked.txt"), "untracked\n").expect("write untracked file");
    fs::write(repo.path().join("ignored.tmp"), "ignored\n").expect("write ignored file");
    fs::write(
        repo.path().join("others-dir").join("untracked.txt"),
        "nested untracked\n",
    )
    .expect("write nested untracked file");
    fs::write(
        repo.path().join("others-dir").join("ignored.tmp"),
        "nested ignored\n",
    )
    .expect("write nested ignored file");

    repo
}

fn stdout_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.to_string())
        .collect()
}

fn stdout_nul_fields(output: &Output) -> Vec<String> {
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
        .map(|field| String::from_utf8(field.to_vec()).expect("expected UTF-8 field"))
        .collect()
}

#[test]
fn ls_files_help_is_visible_and_renders_examples() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["ls-files", "--help"], repo.path());
    assert_cli_success(&output, "ls-files --help should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "ls-files --help should render examples, stdout={stdout}"
    );
}

#[test]
fn ls_files_defaults_to_cached_listing() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files"], repo.path());
    assert_cli_success(&output, "ls-files should succeed");

    assert_eq!(
        stdout_lines(&output),
        vec![
            ".libraignore".to_string(),
            "delete.txt".to_string(),
            "special [name].txt".to_string(),
            "tracked-dir/alpha.txt".to_string(),
            "tracked-dir/bravo.txt".to_string(),
            "tracked.txt".to_string(),
            "中文目录/条目.txt".to_string(),
        ]
    );
}

#[test]
fn ls_files_modified_lists_only_modified_tracked_paths() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--modified"], repo.path());
    assert_cli_success(&output, "ls-files --modified should succeed");

    assert_eq!(stdout_lines(&output), vec!["tracked.txt".to_string()]);
}

#[test]
fn ls_files_deleted_lists_only_missing_tracked_paths() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--deleted"], repo.path());
    assert_cli_success(&output, "ls-files --deleted should succeed");

    assert_eq!(stdout_lines(&output), vec!["delete.txt".to_string()]);
}

#[test]
fn ls_files_others_lists_untracked_paths_without_ignore_filtering() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--others"], repo.path());
    assert_cli_success(&output, "ls-files --others should succeed");

    assert_eq!(
        stdout_lines(&output),
        vec![
            "ignored.tmp".to_string(),
            "others-dir/ignored.tmp".to_string(),
            "others-dir/untracked.txt".to_string(),
            "untracked.txt".to_string(),
        ]
    );
}

#[test]
fn ls_files_exclude_standard_honors_libraignore_for_others() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--others", "--exclude-standard"], repo.path());
    assert_cli_success(
        &output,
        "ls-files --others --exclude-standard should succeed",
    );

    assert_eq!(
        stdout_lines(&output),
        vec![
            "others-dir/untracked.txt".to_string(),
            "untracked.txt".to_string()
        ]
    );
}

#[test]
fn ls_files_stage_and_short_alias_render_same_stage_output() {
    let repo = setup_ls_files_repo();

    let stage = run_libra_command(&["ls-files", "--stage"], repo.path());
    assert_cli_success(&stage, "ls-files --stage should succeed");

    let short = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_cli_success(&short, "ls-files -s should succeed");

    let stage_stdout = String::from_utf8_lossy(&stage.stdout);
    assert!(
        stage_stdout
            .lines()
            .any(|line| line.contains(" 0\ttracked.txt")),
        "--stage output should include stage 0 tracked.txt entry, stdout={stage_stdout}"
    );
    assert_eq!(stage.stdout, short.stdout, "--stage and -s should match");
}

#[test]
fn ls_files_json_uses_standard_envelope() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["--json", "ls-files", "--modified"], repo.path());
    assert_cli_success(&output, "json ls-files --modified should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "ls-files");

    let data = json["data"]
        .as_array()
        .expect("ls-files data should be an array");
    assert_eq!(data.len(), 1);
    assert_eq!(data[0]["path"], "tracked.txt");
    assert_eq!(data[0]["status"], "modified");
    assert_eq!(data[0]["stage"], 0);
    assert!(data[0]["hash"].is_string());
    assert!(data[0]["mode"].is_string());
}

#[test]
fn ls_files_pathspec_filters_to_an_exact_file() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "tracked-dir/alpha.txt"], repo.path());
    assert_cli_success(&output, "ls-files <file> should succeed");

    assert_eq!(
        stdout_lines(&output),
        vec!["tracked-dir/alpha.txt".to_string()]
    );
}

#[test]
fn ls_files_pathspec_filters_to_a_directory_prefix() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "tracked-dir"], repo.path());
    assert_cli_success(&output, "ls-files <dir> should succeed");

    assert_eq!(
        stdout_lines(&output),
        vec![
            "tracked-dir/alpha.txt".to_string(),
            "tracked-dir/bravo.txt".to_string(),
        ]
    );
}

#[test]
fn ls_files_others_pathspec_lists_untracked_paths_under_directory() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--others", "others-dir"], repo.path());
    assert_cli_success(&output, "ls-files --others <dir> should succeed");

    assert_eq!(
        stdout_lines(&output),
        vec![
            "others-dir/ignored.tmp".to_string(),
            "others-dir/untracked.txt".to_string(),
        ]
    );
}

#[test]
fn ls_files_others_exclude_standard_honors_libraignore_for_directory_pathspec() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(
        &["ls-files", "--others", "--exclude-standard", "others-dir"],
        repo.path(),
    );
    assert_cli_success(
        &output,
        "ls-files --others --exclude-standard <dir> should succeed",
    );

    assert_eq!(
        stdout_lines(&output),
        vec!["others-dir/untracked.txt".to_string()]
    );
}

#[test]
fn ls_files_pathspec_is_resolved_from_nested_current_dir() {
    let repo = setup_ls_files_repo();
    let nested_cwd = repo.path().join("nested-cwd");
    fs::create_dir_all(&nested_cwd).expect("create nested cwd");

    let output = run_libra_command(&["ls-files", "../tracked-dir"], &nested_cwd);
    assert_cli_success(&output, "ls-files should resolve pathspecs from cwd");

    assert_eq!(
        stdout_lines(&output),
        vec![
            "../tracked-dir/alpha.txt".to_string(),
            "../tracked-dir/bravo.txt".to_string(),
        ]
    );
}

#[test]
fn ls_files_pathspec_accepts_chinese_names() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "中文目录/条目.txt"], repo.path());
    assert_cli_success(&output, "ls-files should accept chinese pathspecs");

    assert_eq!(stdout_lines(&output), vec!["中文目录/条目.txt".to_string()]);
}

#[test]
fn ls_files_pathspec_accepts_special_character_names() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "special [name].txt"], repo.path());
    assert_cli_success(
        &output,
        "ls-files should accept special-character pathspecs",
    );

    assert_eq!(
        stdout_lines(&output),
        vec!["special [name].txt".to_string()]
    );
}

#[test]
fn ls_files_stage_output_respects_pathspecs() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--stage", "tracked-dir"], repo.path());
    assert_cli_success(&output, "ls-files --stage <dir> should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .all(|line| line.ends_with("tracked-dir/alpha.txt")
                || line.ends_with("tracked-dir/bravo.txt")),
        "stage output should be limited to tracked-dir entries, stdout={stdout}"
    );
}

#[test]
fn ls_files_empty_pathspec_result_is_allowed_without_error_unmatch() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "missing.txt"], repo.path());
    assert_cli_success(
        &output,
        "ls-files without --error-unmatch should allow empty pathspec results",
    );

    assert!(
        output.stdout.is_empty(),
        "stdout should be empty: {:?}",
        output.stdout
    );
}

#[test]
fn ls_files_z_outputs_nul_delimited_records() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "-z", "tracked-dir"], repo.path());
    assert_cli_success(&output, "ls-files -z should succeed");

    assert_eq!(
        stdout_nul_fields(&output),
        vec![
            "tracked-dir/alpha.txt".to_string(),
            "tracked-dir/bravo.txt".to_string(),
        ]
    );
    assert!(
        !output.stdout.contains(&b'\n'),
        "nul output should not contain newlines: {:?}",
        output.stdout
    );
    assert_eq!(
        output.stdout.last(),
        Some(&0),
        "nul output should end with a NUL byte"
    );
}

#[test]
fn ls_files_error_unmatch_fails_for_missing_pathspec() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["ls-files", "--error-unmatch", "missing.txt"], repo.path());
    assert_eq!(output.status.code(), Some(1));

    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report
            .message
            .contains("pathspec 'missing.txt' did not match any files"),
        "message was: {}",
        report.message
    );
}

#[test]
fn ls_files_error_unmatch_fails_when_any_pathspec_is_missing() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(
        &["ls-files", "--error-unmatch", "tracked.txt", "missing.txt"],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(1));

    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report
            .message
            .contains("pathspec 'missing.txt' did not match any files"),
        "message was: {}",
        report.message
    );
}

#[test]
fn ls_files_pathspec_rejects_paths_outside_repo() {
    let repo = setup_ls_files_repo();
    let nested_cwd = repo.path().join("nested-cwd");
    fs::create_dir_all(&nested_cwd).expect("create nested cwd");

    let output = run_libra_command(
        &["ls-files", "--error-unmatch", "../../outside.txt"],
        &nested_cwd,
    );
    assert_eq!(output.status.code(), Some(129));

    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        report.message.contains("outside repository"),
        "message was: {}",
        report.message
    );
}

#[test]
fn ls_files_rejects_z_with_json_output() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["--json", "ls-files", "-z"], repo.path());
    assert_eq!(output.status.code(), Some(129));

    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("ls-files -z cannot be combined"),
        "message was: {}",
        report.message
    );
}

#[test]
fn ls_files_rejects_z_with_machine_output() {
    let repo = setup_ls_files_repo();

    let output = run_libra_command(&["--machine", "ls-files", "-z"], repo.path());
    assert_eq!(output.status.code(), Some(129));

    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("ls-files -z cannot be combined"),
        "message was: {}",
        report.message
    );
}

#[test]
fn ls_files_t_prefixes_status_tags() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Cached files are tagged H.
    let out = run_libra_command(&["ls-files", "-t"], p);
    assert_cli_success(&out, "ls-files -t");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        s.lines().any(|l| l == "H tracked.txt"),
        "cached -> H: {s:?}"
    );
    assert!(
        s.lines().all(|l| l.starts_with("H ")),
        "all cached -> H: {s:?}"
    );

    // Untracked files are tagged ?.
    fs::write(p.join("untracked.txt"), "x\n").unwrap();
    let out = run_libra_command(&["ls-files", "-t", "--others", "--exclude-standard"], p);
    assert_cli_success(&out, "ls-files -t --others");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        s.lines().any(|l| l == "? untracked.txt"),
        "untracked -> ?: {s:?}"
    );

    // Modified files are tagged C.
    fs::write(p.join("tracked.txt"), "tracked changed\n").unwrap();
    let out = run_libra_command(&["ls-files", "-t", "--modified"], p);
    assert_cli_success(&out, "ls-files -t --modified");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        s.lines().any(|l| l == "C tracked.txt"),
        "modified -> C: {s:?}"
    );

    // Deleted files are tagged R.
    fs::remove_file(p.join("tracked.txt")).unwrap();
    let out = run_libra_command(&["ls-files", "-t", "--deleted"], p);
    assert_cli_success(&out, "ls-files -t --deleted");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        s.lines().any(|l| l == "R tracked.txt"),
        "deleted -> R: {s:?}"
    );
}

#[test]
fn ls_files_u_shows_unmerged_conflict_entries() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Build a merge conflict on conf.txt via two divergent branches.
    fs::write(p.join("conf.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "conf.txt"], p), "add conf");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base-conf", "--no-verify"], p),
        "commit base-conf",
    );
    assert_cli_success(&run_libra_command(&["branch", "other"], p), "branch other");
    fs::write(p.join("conf.txt"), "main-change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "conf.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-c", "--no-verify"], p),
        "commit main-c",
    );
    assert_cli_success(&run_libra_command(&["switch", "other"], p), "switch other");
    fs::write(p.join("conf.txt"), "other-change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "conf.txt"], p), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "other-c", "--no-verify"], p),
        "commit other-c",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    // The merge conflicts (non-zero exit expected); the conflict stays in the index.
    let _ = run_libra_command(&["merge", "other"], p);

    // -u lists the three conflict stages for conf.txt in stage format.
    let out = run_libra_command(&["ls-files", "-u"], p);
    assert_cli_success(&out, "ls-files -u");
    let s = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        s.lines().any(|l| l.contains(" 1\tconf.txt")),
        "stage 1: {s:?}"
    );
    assert!(
        s.lines().any(|l| l.contains(" 2\tconf.txt")),
        "stage 2: {s:?}"
    );
    assert!(
        s.lines().any(|l| l.contains(" 3\tconf.txt")),
        "stage 3: {s:?}"
    );
    // -u shows ONLY unmerged entries, not cleanly-staged files.
    assert!(
        !s.contains("tracked.txt"),
        "clean entries excluded from -u: {s:?}"
    );
}

#[test]
fn ls_files_full_name_accepted_as_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // `--full-name` is accepted (Git compatibility) and produces the same
    // repo-root-relative output Libra emits by default.
    let plain = run_libra_command(&["ls-files"], p);
    assert_cli_success(&plain, "ls-files");
    let with_flag = run_libra_command(&["ls-files", "--full-name"], p);
    assert_cli_success(&with_flag, "ls-files --full-name");
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout),
        String::from_utf8_lossy(&with_flag.stdout),
        "--full-name is a no-op matching default output"
    );
    // Paths are repo-root-relative (the `git --full-name` form).
    assert!(
        String::from_utf8_lossy(&with_flag.stdout)
            .lines()
            .any(|l| l == "tracked.txt"),
        "root-relative path present"
    );
}

#[test]
fn test_ls_files_abbrev_shortens_object_name() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("f.txt"), "content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c", "--no-verify"], p),
        "commit",
    );

    // -s shows the full 40-char object name.
    let full = run_libra_command(&["ls-files", "-s", "f.txt"], p);
    assert_cli_success(&full, "ls-files -s");
    let full_out = String::from_utf8_lossy(&full.stdout);
    let full_hash = full_out.split_whitespace().nth(1).expect("hash field");
    assert_eq!(full_hash.len(), 40, "full hash: {full_out:?}");

    // --abbrev=8 truncates the object name to 8 digits.
    let ab8 = run_libra_command(&["ls-files", "-s", "--abbrev=8", "f.txt"], p);
    assert_cli_success(&ab8, "ls-files -s --abbrev=8");
    let ab8_out = String::from_utf8_lossy(&ab8.stdout);
    let ab8_hash = ab8_out.split_whitespace().nth(1).expect("hash field");
    assert_eq!(ab8_hash.len(), 8, "abbrev=8 hash: {ab8_out:?}");
    assert!(
        full_hash.starts_with(ab8_hash),
        "abbrev is a prefix of the full hash"
    );

    // Bare --abbrev defaults to 7.
    let ab = run_libra_command(&["ls-files", "-s", "--abbrev", "f.txt"], p);
    assert_cli_success(&ab, "ls-files -s --abbrev");
    let ab_out = String::from_utf8_lossy(&ab.stdout);
    assert_eq!(
        ab_out.split_whitespace().nth(1).expect("hash").len(),
        7,
        "bare --abbrev = 7: {ab_out:?}"
    );
}

#[test]
fn test_ls_files_ignored() {
    // `-i`/`--ignored` lists the ignored set: `-i -o` shows ignored UNTRACKED files
    // (inverse of `-o`), `-i -c` shows tracked files matching an exclude pattern.
    // `-i` requires `-o`/`-c` plus an exclude source — `--exclude-standard` or an
    // explicit `-x`/`-X` pattern (the latter covered by
    // `test_ls_files_ignored_with_custom_exclude`) — matching git.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join(".libraignore"), "build/\n*.log\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", ".libraignore"], p),
        "add ignore",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ignore", "--no-verify"], p),
        "commit ignore",
    );
    std::fs::create_dir_all(p.join("build")).unwrap();
    std::fs::write(p.join("build/out.o"), "x\n").unwrap();
    std::fs::write(p.join("debug.log"), "log\n").unwrap();
    std::fs::write(p.join("keep.txt"), "normal\n").unwrap();

    let lines = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "ls-files -i");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    };

    // -i -o: ignored untracked files (NOT the non-ignored keep.txt).
    let ignored = lines(&["ls-files", "-i", "-o", "--exclude-standard"]);
    assert!(
        ignored.iter().any(|l| l == "build/out.o") && ignored.iter().any(|l| l == "debug.log"),
        "-i -o lists ignored untracked files: {ignored:?}"
    );
    assert!(
        !ignored.iter().any(|l| l == "keep.txt"),
        "-i -o excludes the non-ignored file: {ignored:?}"
    );
    // Plain -o (no -i) is the inverse: shows keep.txt, not the ignored files.
    let others = lines(&["ls-files", "-o", "--exclude-standard"]);
    assert!(
        others.iter().any(|l| l == "keep.txt") && !others.iter().any(|l| l == "debug.log"),
        "-o (without -i) lists only non-ignored untracked files: {others:?}"
    );

    // -i -c: a tracked file matching an exclude pattern (force-added) is listed.
    std::fs::write(p.join("tracked.log"), "data\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-f", "tracked.log"], p),
        "force-add ignored file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "track ignored", "--no-verify"], p),
        "commit tracked.log",
    );
    let cached_ignored = lines(&["ls-files", "-i", "-c", "--exclude-standard"]);
    assert!(
        cached_ignored.iter().any(|l| l == "tracked.log"),
        "-i -c lists tracked files matching an exclude pattern: {cached_ignored:?}"
    );

    // `-i -o` stays others-only even with a stage-style display flag (`-s`): the
    // force-added ignored TRACKED file must NOT leak in (the cached block only runs
    // under an explicit `-c` in ignored mode).
    let io_stage = lines(&["ls-files", "-i", "-o", "-s", "--exclude-standard"]);
    assert!(
        !io_stage.iter().any(|l| l.contains("tracked.log")),
        "-i -o -s must not list the tracked ignored file: {io_stage:?}"
    );

    // -i requires -o/-c (exit 128) and an exclude source (exit 128), with Git's
    // exact fatal messages.
    let no_mode = run_libra_command(&["ls-files", "-i", "--exclude-standard"], p);
    assert_eq!(
        no_mode.status.code(),
        Some(128),
        "-i without -o/-c exits 128"
    );
    assert!(
        String::from_utf8_lossy(&no_mode.stderr)
            .contains("ls-files -i must be used with either -o or -c"),
        "expected the -o/-c requirement message: {}",
        String::from_utf8_lossy(&no_mode.stderr)
    );
    let no_exclude = run_libra_command(&["ls-files", "-i", "-o"], p);
    assert_eq!(
        no_exclude.status.code(),
        Some(128),
        "-i without exclude source exits 128"
    );
    assert!(
        String::from_utf8_lossy(&no_exclude.stderr)
            .contains("ls-files --ignored needs some exclude pattern"),
        "expected the exclude-source requirement message: {}",
        String::from_utf8_lossy(&no_exclude.stderr)
    );
}

#[test]
fn modified_and_deleted_short_flags_alias_long_forms() {
    let repo = setup_ls_files_repo();
    let p = repo.path();

    // `-m` is `--modified`: the fixture modifies `tracked.txt`.
    let m_short = run_libra_command(&["ls-files", "-m"], p);
    assert_cli_success(&m_short, "ls-files -m");
    let m_long = run_libra_command(&["ls-files", "--modified"], p);
    assert_cli_success(&m_long, "ls-files --modified");
    assert_eq!(
        stdout_lines(&m_short),
        stdout_lines(&m_long),
        "-m must match --modified"
    );
    assert!(
        stdout_lines(&m_short)
            .iter()
            .any(|candidate| candidate.as_str() == "tracked.txt"),
        "-m lists the modified file: {:?}",
        stdout_lines(&m_short)
    );

    // `-d` is `--deleted`: the fixture removes `delete.txt`.
    let d_short = run_libra_command(&["ls-files", "-d"], p);
    assert_cli_success(&d_short, "ls-files -d");
    let d_long = run_libra_command(&["ls-files", "--deleted"], p);
    assert_cli_success(&d_long, "ls-files --deleted");
    assert_eq!(
        stdout_lines(&d_short),
        stdout_lines(&d_long),
        "-d must match --deleted"
    );
    assert!(
        stdout_lines(&d_short)
            .iter()
            .any(|candidate| candidate.as_str() == "delete.txt"),
        "-d lists the deleted file: {:?}",
        stdout_lines(&d_short)
    );
}

/// `-o -x <pattern>` excludes untracked files matching the pattern; `-X <file>`
/// reads additional patterns from a file (gitignore syntax, comments/blanks
/// skipped). Both supplement the `--others` listing.
#[test]
fn test_ls_files_exclude_pattern_and_file() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("keep.rs"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "keep.rs"], p), "add keep.rs");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("a.log"), "l\n").unwrap();
    fs::write(p.join("b.log"), "l\n").unwrap();
    fs::write(p.join("c.dat"), "d\n").unwrap();
    fs::write(p.join("note.txt"), "n\n").unwrap();

    // -x '*.log' drops the logs from the others listing.
    let out = run_libra_command(&["ls-files", "-o", "-x", "*.log"], p);
    assert_cli_success(&out, "ls-files -o -x");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        !listed.contains("a.log") && !listed.contains("b.log"),
        "logs excluded: {listed}"
    );
    assert!(
        listed.contains("c.dat") && listed.contains("note.txt"),
        "others kept: {listed}"
    );

    // -X file: combine *.log + *.dat from a file.
    fs::write(p.join("ex.txt"), "# comment\n\n*.log\n*.dat\n").unwrap();
    let out = run_libra_command(&["ls-files", "-o", "-X", "ex.txt"], p);
    assert_cli_success(&out, "ls-files -o -X");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        !listed.contains("a.log") && !listed.contains("c.dat"),
        "file patterns excluded logs and dat: {listed}"
    );
    assert!(
        listed.contains("note.txt"),
        "unmatched other kept: {listed}"
    );
}

/// `-i -o -x <pattern>` lists ONLY the untracked files matching the explicit
/// pattern (the custom exclude defines the ignored set; `--exclude-standard` is
/// not required when an explicit pattern is supplied).
#[test]
fn test_ls_files_ignored_with_custom_exclude() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("keep.rs"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "keep.rs"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("a.log"), "l\n").unwrap();
    fs::write(p.join("note.txt"), "n\n").unwrap();

    let out = run_libra_command(&["ls-files", "-i", "-o", "-x", "*.log"], p);
    assert_cli_success(&out, "ls-files -i -o -x (no --exclude-standard)");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        listed.contains("a.log"),
        "the matched (ignored) file is listed: {listed}"
    );
    assert!(
        !listed.contains("note.txt"),
        "non-matching others omitted: {listed}"
    );
}

/// A directory exclude pattern (`-x dir/`, or the same via `-X`) excludes every
/// untracked file beneath the directory (gitignore parent-directory semantics),
/// not just an entry literally named `dir`.
#[test]
fn test_ls_files_exclude_directory_pattern() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("keep.rs"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "keep.rs"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::create_dir_all(p.join("build")).unwrap();
    fs::write(p.join("build/a.o"), "o\n").unwrap();
    fs::write(p.join("build/b.o"), "o\n").unwrap();
    fs::write(p.join("top.txt"), "t\n").unwrap();

    // -x 'build/' drops everything under build/.
    let out = run_libra_command(&["ls-files", "-o", "-x", "build/"], p);
    assert_cli_success(&out, "ls-files -o -x build/");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        !listed.contains("build/"),
        "files under build/ excluded: {listed}"
    );
    assert!(listed.contains("top.txt"), "sibling kept: {listed}");

    // -i -o -x 'build/' lists ONLY the files under build/.
    let out = run_libra_command(&["ls-files", "-i", "-o", "-x", "build/"], p);
    assert_cli_success(&out, "ls-files -i -o -x build/");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        listed.contains("build/a.o") && listed.contains("build/b.o"),
        "build files listed: {listed}"
    );
    assert!(
        !listed.contains("top.txt"),
        "non-matching omitted: {listed}"
    );

    // Same directory pattern via -X file.
    fs::write(p.join("ex.txt"), "build/\n").unwrap();
    let out = run_libra_command(&["ls-files", "-o", "-X", "ex.txt"], p);
    assert_cli_success(&out, "ls-files -o -X (dir pattern)");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        !listed.contains("build/a.o"),
        "dir pattern from file excludes subtree: {listed}"
    );
}

/// Git parent-directory dominance: once a directory is excluded, a later
/// whitelist for a child cannot re-include it. `-x build/ -x !build/keep.txt`
/// must NOT surface `build/keep.txt`.
#[test]
fn test_ls_files_exclude_parent_dominance() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("tracked.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::create_dir_all(p.join("build")).unwrap();
    fs::write(p.join("build/a.o"), "o\n").unwrap();
    fs::write(p.join("build/keep.txt"), "k\n").unwrap();
    fs::write(p.join("top.txt"), "t\n").unwrap();

    let out = run_libra_command(
        &["ls-files", "-o", "-x", "build/", "-x", "!build/keep.txt"],
        p,
    );
    assert_cli_success(&out, "ls-files -o -x build/ -x !build/keep.txt");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        !listed.contains("build/"),
        "a child cannot be re-included once its parent dir is excluded: {listed}"
    );
    assert!(listed.contains("top.txt"), "unrelated other kept: {listed}");
}

/// Git source precedence: command-line `-x` patterns rank above `-X` files, so a
/// later inline `-x !pattern` re-includes a file excluded by an `-X` file.
#[test]
fn test_ls_files_exclude_inline_overrides_file() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("tracked.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join("a.log"), "a\n").unwrap();
    fs::write(p.join("b.log"), "b\n").unwrap();
    fs::write(p.join("ex.txt"), "*.log\n").unwrap();

    // -X excludes all *.log; the higher-precedence inline -x re-includes a.log.
    let out = run_libra_command(&["ls-files", "-o", "-X", "ex.txt", "-x", "!a.log"], p);
    assert_cli_success(&out, "ls-files -o -X ex -x !a.log");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        listed.contains("a.log"),
        "inline -x re-includes over -X file: {listed}"
    );
    assert!(
        !listed.contains("b.log"),
        "other *.log stays excluded: {listed}"
    );
}

/// Git cross-source precedence: command-line `-x` outranks `.libraignore`, so an
/// inline negation re-includes a file the standard excludes would drop.
#[test]
fn test_ls_files_exclude_inline_overrides_standard() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("tracked.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit",
    );
    fs::write(p.join(".libraignore"), "*.log\n").unwrap();
    fs::write(p.join("a.log"), "a\n").unwrap();
    fs::write(p.join("b.log"), "b\n").unwrap();

    // .libraignore excludes *.log; the higher-precedence -x negation re-includes a.log.
    let out = run_libra_command(&["ls-files", "-o", "--exclude-standard", "-x", "!a.log"], p);
    assert_cli_success(&out, "ls-files -o --exclude-standard -x !a.log");
    let listed = String::from_utf8(out.stdout).unwrap();
    assert!(
        listed.contains("a.log"),
        "inline -x negation overrides .libraignore: {listed}"
    );
    assert!(
        !listed.contains("b.log"),
        "other *.log stays excluded by .libraignore: {listed}"
    );
}

#[test]
fn test_ls_files_eol_classifies_line_endings() {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("lf.txt"), b"a\nb\n").unwrap();
    fs::write(p.join("crlf.txt"), b"a\r\nb\r\n").unwrap();
    fs::write(p.join("mixed.txt"), b"a\nb\r\n").unwrap();
    fs::write(p.join("noeol.txt"), b"noeol").unwrap();
    fs::write(p.join("bin.bin"), b"\x00\x01\x02\n").unwrap();
    fs::write(p.join("lonecr.txt"), b"a\rb\r").unwrap(); // bare CR -> binary
    fs::write(p.join("ctrl.txt"), b"a\x01\x02\x03\x04\x05b").unwrap(); // control-heavy -> binary
    let files = [
        "lf.txt",
        "crlf.txt",
        "mixed.txt",
        "noeol.txt",
        "bin.bin",
        "lonecr.txt",
        "ctrl.txt",
    ];
    let mut add = vec!["add"];
    add.extend_from_slice(&files);
    assert_cli_success(&run_libra_command(&add, p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c", "--no-verify"], p),
        "commit",
    );

    let mut cmd = vec!["ls-files", "--eol"];
    cmd.extend_from_slice(&files);
    let out = run_libra_command(&cmd, p);
    assert_cli_success(&out, "ls-files --eol");
    let text = String::from_utf8_lossy(&out.stdout);

    // Byte-exact field layout matches `git ls-files --eol`
    // (`i/%-5s w/%-5s attr/%-17s\t<path>`), with empty attr. Binary detection
    // covers NUL, a bare CR, and a non-printable-heavy buffer (Git's heuristic).
    for (path, eol) in [
        ("lf.txt", "lf"),
        ("crlf.txt", "crlf"),
        ("mixed.txt", "mixed"),
        ("noeol.txt", "none"),
        ("bin.bin", "-text"),
        ("lonecr.txt", "-text"),
        ("ctrl.txt", "-text"),
    ] {
        let expected = format!("i/{eol:<5} w/{eol:<5} attr/{:<17}\t{path}", "");
        assert!(
            text.lines().any(|l| l == expected),
            "expected line {expected:?} in:\n{text}"
        );
    }

    // `--eol` composes with `-t` (tag prefix) and `-s` (mode/oid/stage prefix):
    // the eol column sits before the path, after the tag/stage prefix (Git).
    let t = run_libra_command(&["ls-files", "-t", "--eol", "lf.txt"], p);
    assert_cli_success(&t, "ls-files -t --eol");
    let expected_t = format!("H i/{e:<5} w/{e:<5} attr/{:<17}\tlf.txt", "", e = "lf");
    assert_eq!(
        String::from_utf8_lossy(&t.stdout).trim_end(),
        expected_t,
        "-t --eol composes the tag prefix before the eol column"
    );

    let s = run_libra_command(&["ls-files", "-s", "--eol", "lf.txt"], p);
    assert_cli_success(&s, "ls-files -s --eol");
    let s_out = String::from_utf8_lossy(&s.stdout);
    assert!(
        s_out.contains(&format!(
            "\ti/{e:<5} w/{e:<5} attr/{:<17}\tlf.txt",
            "",
            e = "lf"
        )),
        "-s --eol inserts the eol column after the stage record: {s_out}"
    );
}

#[test]
fn test_literal_pathspecs_disables_magic() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("x.txt"), "x\n").unwrap();
    fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "add both",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "files", "--no-verify"], p),
        "commit",
    );
    let out = run_libra_command(
        &["--literal-pathspecs", "ls-files", "--", ":(glob)*.txt"],
        p,
    );
    assert_cli_success(&out, "ls-files literal magic");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        ":(glob)*.txt is a literal name: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// SW-07 (M-CLI C4, plan issues/490): a skip-worktree entry tags `S` under
/// `-t`/`-v`, is never reported deleted/modified, and is excluded from the
/// `-d`/`-m` listings (git's `if (ce_skip_worktree(ce)) continue;`).
#[test]
fn test_ls_files_tags_skip_worktree() {
    let repo = setup_ls_files_repo();
    let root = repo.path();

    super::mark_skip_worktree(root, "tracked.txt");
    assert!(
        super::skip_worktree_set(root, "tracked.txt"),
        "precondition: the bit must be set through the index API"
    );

    // `S` wins over the worktree-state tags: even with the file deleted or
    // modified the entry tags `S` and never lists under `-d`/`-m`.
    let deleted = fs::rename(root.join("tracked.txt"), root.join("tracked.bak"));
    assert!(deleted.is_ok(), "delete the worktree copy");
    let list = run_libra_command(&["ls-files", "-t"], root);
    assert_cli_success(&list, "-t on a marked entry");
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("S tracked.txt"),
        "deleted marked entry must tag S: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&list.stdout).contains("R tracked.txt"),
        "a marked entry must never tag R: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    let deleted_list = run_libra_command(&["ls-files", "-d"], root);
    assert!(
        !String::from_utf8_lossy(&deleted_list.stdout).contains("tracked.txt"),
        "-d must not list marked entries: {}",
        String::from_utf8_lossy(&deleted_list.stdout)
    );

    // Restore the file, modify it: same `S` rule, `-m` stays silent for it.
    fs::rename(root.join("tracked.bak"), root.join("tracked.txt")).expect("restore");
    fs::write(root.join("tracked.txt"), "modified\n").expect("modify");
    let list = run_libra_command(&["ls-files", "-t"], root);
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("S tracked.txt"),
        "modified marked entry must tag S: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    let modified_list = run_libra_command(&["ls-files", "-m"], root);
    assert!(
        !String::from_utf8_lossy(&modified_list.stdout).contains("tracked.txt"),
        "-m must not list marked entries: {}",
        String::from_utf8_lossy(&modified_list.stdout)
    );

    // Ordinary entries still tag `H`, and `-v` equals `-t` output (Libra has
    // no assume-unchanged lowercase spelling).
    let list = run_libra_command(&["ls-files", "-t"], root);
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("H tracked-dir/alpha.txt"),
        "plain entries tag H: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    let t = run_libra_command(&["ls-files", "-t"], root);
    let v = run_libra_command(&["ls-files", "-v"], root);
    assert_eq!(
        String::from_utf8_lossy(&t.stdout),
        String::from_utf8_lossy(&v.stdout),
        "-v must match -t while assume-unchanged is unsupported"
    );

    // The JSON shape is unchanged (the extended flag is not serialized).
    let json = run_libra_command(&["--json", "ls-files"], root);
    assert_cli_success(&json, "json ls-files");
    let parsed = parse_json_stdout(&json);
    assert!(
        parsed["data"]
            .as_array()
            .expect("entries")
            .iter()
            .any(|e| e["path"] == "tracked.txt"),
        "json must still list the marked entry: {parsed}"
    );
}

/// WT-06 / issue #476 M-ITA-VIEW V7: `ls-files -s` shows the intent-to-add
/// entry as the canonical empty blob at stage 0.
#[test]
fn ls_files_short_shows_intent_to_add_empty_blob() {
    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );

    let output = run_libra_command(&["ls-files", "-s"], root);
    assert_cli_success(&output, "ls-files -s");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.lines()
            .any(|line| line == format!("100644 {EMPTY_BLOB} 0\tnew.txt")),
        "V7 expected empty-blob entry: {text:?}"
    );
}

/// Issue #490 / TC-0046 support surface: `ls-files --debug` prints Git's cached
/// stat block after each record, so a caller can prove that `add --refresh`
/// never rewrites a skip-worktree entry's cached stat.
#[test]
fn ls_files_debug_prints_cached_stat_block() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();

    let out = run_libra_command(&["ls-files", "--debug", "tracked.txt"], root);
    super::assert_cli_success(&out, "ls-files --debug");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.first().copied(),
        Some("tracked.txt"),
        "path line first: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.trim_start().starts_with("ctime: ")),
        "ctime line: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.trim_start().starts_with("mtime: ")),
        "mtime line: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.trim_start().starts_with("dev: ") && line.contains("\tino: ")),
        "dev/ino line: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.trim_start().starts_with("uid: ") && line.contains("\tgid: ")),
        "uid/gid line: {text}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.trim_start().starts_with("size: ") && line.contains("\tflags: ")),
        "size/flags line: {text}"
    );
    // The stat pair is `<seconds>:<nanoseconds>` on both time lines.
    for key in ["ctime: ", "mtime: "] {
        let line = lines
            .iter()
            .find(|line| line.trim_start().starts_with(key))
            .expect("time line present");
        let value = line.trim_start().trim_start_matches(key).trim();
        assert_eq!(
            value.split(':').count(),
            2,
            "{key} must render seconds:nanos, got {value}"
        );
    }

    // `-s` composes: the stage record comes first, then the debug block.
    let staged = run_libra_command(&["ls-files", "-s", "--debug", "tracked.txt"], root);
    super::assert_cli_success(&staged, "ls-files -s --debug");
    let staged_text = String::from_utf8_lossy(&staged.stdout).to_string();
    assert!(
        staged_text.starts_with("100644 "),
        "the stage record keeps its shape: {staged_text}"
    );
    assert!(
        staged_text.contains("  mtime: "),
        "the debug block follows the stage record: {staged_text}"
    );

    // Untracked rows (`-o`) carry no cached stat, so they print only the path.
    fs::write(root.join("untracked.txt"), "u\n").expect("write untracked file");
    let others = run_libra_command(&["ls-files", "-o", "--debug", "untracked.txt"], root);
    super::assert_cli_success(&others, "ls-files -o --debug");
    assert_eq!(
        String::from_utf8_lossy(&others.stdout).trim(),
        "untracked.txt",
        "an untracked row has no cached stat block"
    );
}

/// Issue #490 / TC-0046: `add --refresh` must not rewrite a skip-worktree
/// entry's cached stat (Git never refreshes sparse entries).
#[test]
fn add_refresh_leaves_skip_worktree_stat_untouched() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("sparse_entry"), "sparse\n").expect("write sparse_entry");
    super::assert_cli_success(
        &run_libra_command(&["add", "sparse_entry"], root),
        "stage sparse_entry",
    );
    super::assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "sparse_entry"], root),
        "mark skip-worktree",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "sparse", "--no-verify"], root),
        "commit sparse_entry",
    );
    fs::remove_file(root.join("sparse_entry")).expect("delete the worktree copy");

    let before = run_libra_command(&["ls-files", "--debug", "sparse_entry"], root);
    super::assert_cli_success(&before, "ls-files --debug before");
    let before_stat: Vec<String> = String::from_utf8_lossy(&before.stdout)
        .lines()
        .filter(|line| line.trim_start().starts_with("mtime: "))
        .map(str::to_string)
        .collect();

    let refresh = run_libra_command(&["add", "--refresh", "sparse_entry"], root);
    assert_eq!(
        refresh.status.code(),
        Some(1),
        "a sparse pathspec must be refused (t3705#10): {}",
        String::from_utf8_lossy(&refresh.stderr)
    );

    let after = run_libra_command(&["ls-files", "--debug", "sparse_entry"], root);
    super::assert_cli_success(&after, "ls-files --debug after");
    let after_stat: Vec<String> = String::from_utf8_lossy(&after.stdout)
        .lines()
        .filter(|line| line.trim_start().starts_with("mtime: "))
        .map(str::to_string)
        .collect();
    assert_eq!(
        before_stat, after_stat,
        "add --refresh must not update a skip-worktree entry's cached stat"
    );

    let staged = run_libra_command(&["diff", "--staged", "--", "sparse_entry"], root);
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "the sparse entry must stay unstaged"
    );
}

/// PM-11: `-o` excludes every index path, including unmerged conflict stages.
#[test]
fn ls_files_others_excludes_unmerged_paths() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let p = repo.path();
    std::fs::write(p.join("f"), "base\n").unwrap();
    std::fs::write(p.join("g.log"), "base\n").unwrap();
    std::fs::write(p.join("k"), "keep\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "f", "g.log", "k"], p),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    std::fs::write(p.join("f"), "side\n").unwrap();
    std::fs::write(p.join("g.log"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f", "g.log"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], p),
        "commit side",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("f"), "main\n").unwrap();
    std::fs::write(p.join("g.log"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f", "g.log"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );
    // The merge fails with conflicts; the fixture then asserts both are unmerged.
    let _ = run_libra_command(&["merge", "side"], p);
    let unmerged = run_libra_command(&["ls-files", "-u"], p);
    assert_cli_success(&unmerged, "ls-files -u");
    let merged_paths: std::collections::BTreeSet<String> =
        String::from_utf8_lossy(&unmerged.stdout)
            .lines()
            .filter_map(|line| line.split('\t').nth(1).map(str::to_string))
            .collect();
    assert_eq!(
        merged_paths,
        ["f".to_string(), "g.log".to_string()]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "fixture conflict stages"
    );

    std::fs::write(p.join(".gitignore"), "*.log\n").unwrap();
    std::fs::write(p.join("u.txt"), "u\n").unwrap();
    std::fs::write(p.join("ign.log"), "ign\n").unwrap();

    // AC1: untracked files include the conflict paths' neighbours only.
    let out = run_libra_command(&["ls-files", "-o"], p);
    assert_cli_success(&out, "AC1");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        ".gitignore\nign.log\nu.txt\n",
        "AC1"
    );

    // AC2: the ignored file is filtered by the standard excludes.
    let out = run_libra_command(&["ls-files", "-o", "--exclude-standard"], p);
    assert_cli_success(&out, "AC2");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        ".gitignore\nu.txt\n",
        "AC2"
    );

    // AC3: `-i -o` lists only the ignored file; the unmerged `g.log` is not untracked.
    let out = run_libra_command(&["ls-files", "-i", "-o", "--exclude-standard"], p);
    assert_cli_success(&out, "AC3");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ign.log\n", "AC3");

    // AC4: an add/add conflict in a clean tree lists nothing.
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let p = repo.path();
    std::fs::write(p.join("r"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r"], p), "add r");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit r",
    );
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    std::fs::write(p.join("b"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], p), "add side b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side-b", "--no-verify"], p),
        "commit side b",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("b"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], p), "add main b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-b", "--no-verify"], p),
        "commit main b",
    );
    let _ = run_libra_command(&["merge", "side"], p);
    let out = run_libra_command(&["ls-files", "-o"], p);
    assert_cli_success(&out, "AC4");
    assert!(
        out.stdout.is_empty(),
        "AC4: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// PM-12: every cached listing (plain, `-c`, `-z`, `--json`, `-v`) walks all
/// index stages, so an unmerged path prints one line per stage.
#[test]
fn ls_files_lists_each_unmerged_stage() {
    let build = || {
        let repo = tempdir().expect("failed to create repository root");
        init_repo_via_cli(repo.path());
        configure_identity_via_cli(repo.path());
        (repo,)
    };
    let (repo,) = build();
    let p = repo.path();
    std::fs::write(p.join("f"), "base\n").unwrap();
    std::fs::write(p.join("k"), "keep\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f", "k"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    std::fs::write(p.join("f"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], p),
        "commit side",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("f"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );
    let _ = run_libra_command(&["merge", "side"], p);
    let unmerged = run_libra_command(&["ls-files", "-u"], p);
    assert_cli_success(&unmerged, "fixture -u");
    assert_eq!(String::from_utf8_lossy(&unmerged.stdout).lines().count(), 3);

    // AC1/AC2: plain and `-c` both list one line per stage.
    for args in [vec!["ls-files"], vec!["ls-files", "-c"]] {
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, &format!("{args:?}"));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "f\nf\nf\nk\n",
            "{args:?}"
        );
    }

    // AC3: NUL-delimited output keeps the same rows.
    let out = run_libra_command(&["ls-files", "-z"], p);
    assert_cli_success(&out, "AC3");
    assert_eq!(out.stdout, b"f\0f\0f\0k\0", "AC3");

    // AC5: `-v` tags unmerged stages `M` and the stage-0 entry `H`.
    let out = run_libra_command(&["ls-files", "-v"], p);
    assert_cli_success(&out, "AC5");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "M f\nM f\nM f\nH k\n",
        "AC5"
    );

    // AC6: the JSON array carries the same (path, stage) multiset.
    let out = run_libra_command(&["--json", "ls-files"], p);
    assert_cli_success(&out, "AC6");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("AC6 JSON");
    let mut pairs: Vec<(String, u64)> = json["data"]
        .as_array()
        .expect("AC6 data array")
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap_or_default().to_string(),
                entry["stage"].as_u64().unwrap_or(u64::MAX),
            )
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("f".to_string(), 1),
            ("f".to_string(), 2),
            ("f".to_string(), 3),
            ("k".to_string(), 0)
        ],
        "AC6"
    );

    // AC4: an add/add conflict prints both stages (2/3) plus the clean entry.
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    let p = repo.path();
    std::fs::write(p.join("k"), "keep\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "k"], p), "add k");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    std::fs::write(p.join("b"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], p), "add side b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side-b", "--no-verify"], p),
        "commit side b",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("b"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b"], p), "add main b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-b", "--no-verify"], p),
        "commit main b",
    );
    let _ = run_libra_command(&["merge", "side"], p);
    let out = run_libra_command(&["ls-files"], p);
    assert_cli_success(&out, "AC4");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "b\nb\nk\n", "AC4");
}

fn ls_cwd_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::create_dir_all(p.join("sub")).unwrap();
    std::fs::write(p.join("root.txt"), "root").unwrap();
    std::fs::write(p.join("sub/foo1"), "a").unwrap();
    std::fs::write(p.join("sub/foo2"), "b").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    repo
}

fn ls_lines(repo: &std::path::Path, args: &[&str]) -> Vec<String> {
    let out = run_libra_command(args, &repo.join("sub"));
    assert_cli_success(&out, "ls-files");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn subdir_default_uses_cwd_relative_paths() {
    let repo = ls_cwd_fixture();
    assert_eq!(ls_lines(repo.path(), &["ls-files"]), ["foo1", "foo2"]);
}

#[test]
fn subdir_default_excludes_root_siblings() {
    let repo = ls_cwd_fixture();
    let lines = ls_lines(repo.path(), &["ls-files"]);
    assert!(!lines.iter().any(|line| line.contains("root.txt")));
}

#[test]
fn root_default_remains_repo_relative() {
    let repo = ls_cwd_fixture();
    let out = run_libra_command(&["ls-files"], repo.path());
    assert_cli_success(&out, "root ls-files");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let lines: Vec<&str> = stdout.lines().collect();
    for expected in ["root.txt", "sub/foo1", "sub/foo2"] {
        assert!(
            lines.contains(&expected),
            "root listing has {expected}: {lines:?}"
        );
    }
}

#[test]
fn subdir_full_name_uses_repo_relative_paths() {
    let repo = ls_cwd_fixture();
    assert_eq!(
        ls_lines(repo.path(), &["ls-files", "--full-name"]),
        ["sub/foo1", "sub/foo2"]
    );
}

#[test]
fn subdir_full_name_keeps_implicit_scope() {
    let repo = ls_cwd_fixture();
    let lines = ls_lines(repo.path(), &["ls-files", "--full-name"]);
    assert!(!lines.iter().any(|line| line.contains("root.txt")));
}

#[test]
fn subdir_short_projects_only_path() {
    let repo = ls_cwd_fixture();
    let lines = ls_lines(repo.path(), &["ls-files", "-s"]);
    assert!(lines.iter().all(|line| line.contains("\tfoo")));
}

#[test]
fn subdir_stage_alias_matches_short() {
    let repo = ls_cwd_fixture();
    let short = ls_lines(repo.path(), &["ls-files", "-s"]);
    let stage = ls_lines(repo.path(), &["ls-files", "--stage"]);
    assert_eq!(stage, short);
}

#[test]
fn subdir_tag_projects_only_path() {
    let repo = ls_cwd_fixture();
    let lines = ls_lines(repo.path(), &["ls-files", "-t"]);
    assert_eq!(lines, ["H foo1", "H foo2"]);
}

#[test]
fn subdir_debug_projects_only_record_path() {
    let repo = ls_cwd_fixture();
    let lines = ls_lines(repo.path(), &["ls-files", "--debug"]);
    assert_eq!(lines.first().map(String::as_str), Some("foo1"));
    assert!(lines.iter().any(|line| line.contains("ctime:")));
}

#[test]
fn subdir_others_respects_scope() {
    let repo = ls_cwd_fixture();
    std::fs::write(repo.path().join("sub/untracked"), "u").unwrap();
    assert_eq!(ls_lines(repo.path(), &["ls-files", "-o"]), ["untracked"]);
}

#[test]
fn subdir_cached_respects_scope() {
    let repo = ls_cwd_fixture();
    assert_eq!(ls_lines(repo.path(), &["ls-files", "-c"]), ["foo1", "foo2"]);
}

#[test]
fn subdir_ignored_others_respects_scope() {
    let repo = ls_cwd_fixture();
    std::fs::write(repo.path().join(".gitignore"), "sub/ignored.txt\n").unwrap();
    std::fs::write(repo.path().join("sub/ignored.txt"), "i").unwrap();
    assert_eq!(
        ls_lines(repo.path(), &["ls-files", "-i", "-o", "--exclude-standard"]),
        ["ignored.txt"]
    );
}

#[test]
fn subdir_ignored_cached_respects_scope() {
    let repo = ls_cwd_fixture();
    std::fs::write(repo.path().join(".gitignore"), "sub/tracked_ignored\n").unwrap();
    std::fs::write(repo.path().join("sub/tracked_ignored"), "t").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-f", "sub/tracked_ignored"], repo.path()),
        "force add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ignored", "--no-verify"], repo.path()),
        "commit ignored",
    );
    assert_eq!(
        ls_lines(repo.path(), &["ls-files", "-i", "-c", "--exclude-standard"]),
        ["tracked_ignored"]
    );
}

#[test]
fn subdir_error_unmatch_resolves_plain_spec_from_cwd() {
    let repo = ls_cwd_fixture();
    assert_eq!(
        ls_lines(repo.path(), &["ls-files", "--error-unmatch", "foo1"]),
        ["foo1"]
    );
}

#[test]
fn subdir_error_unmatch_rejects_redundant_sub_prefix() {
    let repo = ls_cwd_fixture();
    let out = run_libra_command(
        &["ls-files", "--error-unmatch", "sub/foo1"],
        &repo.path().join("sub"),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"));
}

#[test]
fn subdir_parent_pathspec_selects_root_file() {
    let repo = ls_cwd_fixture();
    assert_eq!(
        ls_lines(repo.path(), &["ls-files", "../root.txt"]),
        ["../root.txt"]
    );
}

#[test]
fn subdir_top_pathspec_selects_root_file() {
    let repo = ls_cwd_fixture();
    assert_eq!(
        ls_lines(repo.path(), &["ls-files", ":(top)root.txt"]),
        ["../root.txt"]
    );
}

#[test]
fn subdir_json_keeps_root_relative_paths_with_scoped_set() {
    let repo = ls_cwd_fixture();
    let out = run_libra_command(&["--json", "ls-files"], &repo.path().join("sub"));
    assert_cli_success(&out, "json ls-files");
    let json = parse_json_stdout(&out);
    let paths: Vec<&str> = json["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["sub/foo1", "sub/foo2"]);
}

#[test]
fn subdir_machine_keeps_root_relative_paths_with_scoped_set() {
    let repo = ls_cwd_fixture();
    let out = run_libra_command(&["--machine", "ls-files"], &repo.path().join("sub"));
    assert_cli_success(&out, "machine ls-files");
    let machine = String::from_utf8_lossy(&out.stdout);
    assert!(machine.contains("\"path\":\"sub/foo1\""), "{machine}");
    assert!(machine.contains("\"path\":\"sub/foo2\""), "{machine}");
    assert!(!machine.contains("root.txt"));
}

#[test]
fn lf01_partial_cached() {
    let repo = setup_ls_files_repo();

    // Partial match: stdout prints matched cached path, exit code is 1, stderr reports LBR-CLI-003.
    let partial = run_libra_command(
        &["ls-files", "--error-unmatch", "tracked.txt", "missing.txt"],
        repo.path(),
    );
    assert_eq!(partial.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&partial.stdout),
        "tracked.txt\n",
        "matched cached paths must be emitted to stdout before reporting unmatched error"
    );
    let (_, report) = parse_cli_error_stderr(&partial.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(report.message.contains("missing.txt"));

    // `-s` and `-z` forms preserve the same render-before-error contract.
    let partial_z = run_libra_command(
        &[
            "ls-files",
            "-z",
            "--error-unmatch",
            "tracked.txt",
            "missing.txt",
        ],
        repo.path(),
    );
    assert_eq!(partial_z.status.code(), Some(1));
    assert_eq!(partial_z.stdout, b"tracked.txt\0");

    // All unmatched: text stdout is empty, exit code is 1.
    let all_missing = run_libra_command(
        &[
            "ls-files",
            "--error-unmatch",
            "missing1.txt",
            "missing2.txt",
        ],
        repo.path(),
    );
    assert_eq!(all_missing.status.code(), Some(1));
    assert!(
        all_missing.stdout.is_empty(),
        "stdout must be empty when all pathspecs are unmatched, got: {:?}",
        String::from_utf8_lossy(&all_missing.stdout)
    );
    let (_, report) = parse_cli_error_stderr(&all_missing.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn lf01_partial_others() {
    let repo = setup_ls_files_repo();

    let partial = run_libra_command(
        &[
            "ls-files",
            "--others",
            "--error-unmatch",
            "untracked.txt",
            "missing.txt",
        ],
        repo.path(),
    );
    assert_eq!(partial.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&partial.stdout),
        "untracked.txt\n",
        "matched untracked paths must be emitted to stdout before reporting unmatched error"
    );
    let (_, report) = parse_cli_error_stderr(&partial.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(report.message.contains("missing.txt"));

    let all_missing = run_libra_command(
        &["ls-files", "--others", "--error-unmatch", "missing.txt"],
        repo.path(),
    );
    assert_eq!(all_missing.status.code(), Some(1));
    assert!(all_missing.stdout.is_empty());
}

#[test]
fn lf01_machine_error_unmatch() {
    let repo = setup_ls_files_repo();

    // --json all unmatched -> stdout carries existing `data: []` envelope, exit 1, stderr LBR-CLI-003.
    let json_none = run_libra_command(
        &["--json", "ls-files", "--error-unmatch", "missing.txt"],
        repo.path(),
    );
    assert_eq!(json_none.status.code(), Some(1));
    let json_none_val = parse_json_stdout(&json_none);
    assert_eq!(json_none_val["ok"], true);
    assert_eq!(json_none_val["command"], "ls-files");
    assert_eq!(json_none_val["data"].as_array().map(Vec::len), Some(0));
    let (_, report) = parse_cli_error_stderr(&json_none.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");

    // --json partial unmatched -> stdout carries matched entry in `data`, exit 1.
    let json_partial = run_libra_command(
        &[
            "--json",
            "ls-files",
            "--error-unmatch",
            "tracked.txt",
            "missing.txt",
        ],
        repo.path(),
    );
    assert_eq!(json_partial.status.code(), Some(1));
    let json_partial_val = parse_json_stdout(&json_partial);
    assert_eq!(json_partial_val["ok"], true);
    let paths: Vec<&str> = json_partial_val["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(paths, vec!["tracked.txt"]);
    let (_, report) = parse_cli_error_stderr(&json_partial.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");

    // --machine all unmatched -> single-line JSON `data: []` on stdout, exit 1.
    let machine_none = run_libra_command(
        &["--machine", "ls-files", "--error-unmatch", "missing.txt"],
        repo.path(),
    );
    assert_eq!(machine_none.status.code(), Some(1));
    let machine_none_text = String::from_utf8_lossy(&machine_none.stdout);
    let machine_none_lines: Vec<&str> = machine_none_text.lines().collect();
    assert_eq!(machine_none_lines.len(), 1, "{machine_none_text}");
    let machine_none_val: serde_json::Value =
        serde_json::from_str(machine_none_lines[0]).expect("valid machine stdout json");
    assert_eq!(machine_none_val["ok"], true);
    assert_eq!(machine_none_val["data"].as_array().map(Vec::len), Some(0));
    let (_, report) = parse_cli_error_stderr(&machine_none.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");

    // --machine partial unmatched -> single-line JSON with matched entry on stdout, exit 1.
    let machine_partial = run_libra_command(
        &[
            "--machine",
            "ls-files",
            "--error-unmatch",
            "tracked.txt",
            "missing.txt",
        ],
        repo.path(),
    );
    assert_eq!(machine_partial.status.code(), Some(1));
    let machine_partial_text = String::from_utf8_lossy(&machine_partial.stdout);
    let machine_partial_lines: Vec<&str> = machine_partial_text.lines().collect();
    assert_eq!(machine_partial_lines.len(), 1, "{machine_partial_text}");
    let machine_partial_val: serde_json::Value =
        serde_json::from_str(machine_partial_lines[0]).expect("valid machine stdout json");
    let machine_paths: Vec<&str> = machine_partial_val["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|e| e["path"].as_str())
        .collect();
    assert_eq!(machine_paths, vec!["tracked.txt"]);
    let (_, report) = parse_cli_error_stderr(&machine_partial.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[test]
fn lf01_read_only() {
    use std::collections::BTreeMap;

    fn snapshot_tree(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        fn walk(
            base: &std::path::Path,
            dir: &std::path::Path,
            out: &mut BTreeMap<String, Vec<u8>>,
        ) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .expect("strip prefix")
                    .to_string_lossy()
                    .replace('\\', "/");
                // Skip transient lock/sqlite journal files outside tracked repo state.
                if rel.ends_with(".lock")
                    || rel.ends_with("-wal")
                    || rel.ends_with("-shm")
                    || rel.ends_with("-journal")
                    || rel == ".libra/libra.db"
                    || rel == ".libra/libra.redb"
                    || rel.starts_with(".libra/redb/")
                    || rel.starts_with(".libra/object-index-repair-locks")
                {
                    continue;
                }
                if path.is_dir() {
                    walk(base, &path, out);
                } else if let Ok(bytes) = fs::read(&path) {
                    out.insert(rel, bytes);
                }
            }
        }
        walk(root, root, &mut out);
        out
    }

    let repo = setup_ls_files_repo();
    let head_before = run_libra_command(&["show-ref"], repo.path()).stdout;
    let before = snapshot_tree(repo.path());

    let out1 = run_libra_command(
        &["ls-files", "--error-unmatch", "tracked.txt", "missing.txt"],
        repo.path(),
    );
    assert_eq!(out1.status.code(), Some(1));
    let out2 = run_libra_command(
        &[
            "ls-files",
            "--others",
            "--error-unmatch",
            "untracked.txt",
            "missing.txt",
        ],
        repo.path(),
    );
    assert_eq!(out2.status.code(), Some(1));

    let head_after = run_libra_command(&["show-ref"], repo.path()).stdout;
    let after = snapshot_tree(repo.path());
    assert_eq!(head_before, head_after);
    assert_eq!(before, after);
}

fn create_minimal_git_dir(git_dir: &std::path::Path) {
    fs::create_dir_all(git_dir.join("objects")).expect("create .git/objects");
    fs::create_dir_all(git_dir.join("refs")).expect("create .git/refs");
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").expect("write .git/HEAD");
}

#[test]
fn lf02_nested_boundaries() {
    let repo = tempdir().expect("create lf02 repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked.txt");
    fs::write(root.join(".gitignore"), "ignored_nested/\n*.ignored\n").expect("write .gitignore");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt", ".gitignore"], root),
        "add tracked files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );

    // 1. Valid nested Git repo with files inside.
    let nested_nonempty = root.join("nested_nonempty");
    create_minimal_git_dir(&nested_nonempty.join(".git"));
    fs::write(nested_nonempty.join("inner.txt"), "inner\n").expect("write inner.txt");

    // 2. Empty nested Git repo.
    let nested_empty = root.join("nested_empty");
    create_minimal_git_dir(&nested_empty.join(".git"));

    // 3. Nested Git repo inside a subdirectory.
    let nested_deep = root.join("sub/nested_deep");
    create_minimal_git_dir(&nested_deep.join(".git"));
    fs::write(nested_deep.join("deep.txt"), "deep\n").expect("write deep.txt");

    // 4. Nested Git repo using a `.git` gitdir pointer file.
    let ext_gitdir = tempdir().expect("create external gitdir");
    create_minimal_git_dir(ext_gitdir.path());
    let nested_gitfile = root.join("nested_gitfile");
    fs::create_dir_all(&nested_gitfile).expect("create nested_gitfile");
    fs::write(
        nested_gitfile.join(".git"),
        format!("gitdir: {}\n", ext_gitdir.path().display()),
    )
    .expect("write .git pointer");
    fs::write(nested_gitfile.join("gf.txt"), "gf\n").expect("write gf.txt");

    // 5. Nested Libra repo initialized via `libra init`.
    let nested_libra = root.join("nested_libra");
    fs::create_dir_all(&nested_libra).expect("create nested_libra");
    init_repo_via_cli(&nested_libra);
    fs::write(nested_libra.join("inside.txt"), "inside\n").expect("write inside.txt");

    // 6. Ignored nested Git repo (for `--exclude-standard` branch).
    let ignored_nested = root.join("ignored_nested");
    create_minimal_git_dir(&ignored_nested.join(".git"));
    fs::write(ignored_nested.join("secret.txt"), "secret\n").expect("write secret.txt");

    // 7. Fake `.git` directory (empty) and fake `.git` file (invalid pointer):
    // Git 2.56.0 does NOT treat these as nested repositories — recurses inside.
    let fake_gitdir = root.join("fake_gitdir");
    fs::create_dir_all(fake_gitdir.join(".git")).expect("create fake .git dir");
    fs::write(fake_gitdir.join("fd.txt"), "fd\n").expect("write fd.txt");

    let fake_gitfile = root.join("fake_gitfile");
    fs::create_dir_all(&fake_gitfile).expect("create fake_gitfile");
    fs::write(fake_gitfile.join(".git"), "not a gitdir\n").expect("write fake .git file");
    fs::write(fake_gitfile.join("ff.txt"), "ff\n").expect("write ff.txt");

    // 8. Regular non-nested untracked directory and file (AC5).
    fs::create_dir_all(root.join("regular")).expect("create regular dir");
    fs::write(root.join("regular/a.txt"), "a\n").expect("write regular/a.txt");
    fs::write(root.join("untracked.txt"), "u\n").expect("write untracked.txt");

    // AC1, AC2, AC5: plain `-o` (unfiltered branch) emits boundary `<dir>/` and no inner files.
    let plain = run_libra_command(&["ls-files", "-o"], root);
    assert_cli_success(&plain, "ls-files -o");
    let plain_lines: Vec<&str> = std::str::from_utf8(&plain.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        plain_lines,
        vec![
            "fake_gitdir/fd.txt",
            "fake_gitfile/ff.txt",
            "ignored_nested/",
            "nested_empty/",
            "nested_gitfile/",
            "nested_libra/",
            "nested_nonempty/",
            "regular/a.txt",
            "sub/nested_deep/",
            "untracked.txt",
        ]
    );

    // `--exclude-standard` branch (`respect_ignore = true`) also enforces boundaries and excludes ignored nested repo.
    let std_ign = run_libra_command(&["ls-files", "-o", "--exclude-standard"], root);
    assert_cli_success(&std_ign, "ls-files -o --exclude-standard");
    let std_lines: Vec<&str> = std::str::from_utf8(&std_ign.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        std_lines,
        vec![
            "fake_gitdir/fd.txt",
            "fake_gitfile/ff.txt",
            "nested_empty/",
            "nested_gitfile/",
            "nested_libra/",
            "nested_nonempty/",
            "regular/a.txt",
            "sub/nested_deep/",
            "untracked.txt",
        ]
    );

    // Pathspec matching on boundary record (matches `nested_nonempty` and `nested_nonempty/`, NOT inner file).
    let ps_dir = run_libra_command(&["ls-files", "-o", "nested_nonempty"], root);
    assert_cli_success(&ps_dir, "ls-files -o nested_nonempty");
    assert_eq!(
        String::from_utf8_lossy(&ps_dir.stdout),
        "nested_nonempty/\n"
    );
    let ps_inner = run_libra_command(&["ls-files", "-o", "nested_nonempty/inner.txt"], root);
    assert_cli_success(&ps_inner, "ls-files -o nested_nonempty/inner.txt");
    assert!(ps_inner.stdout.is_empty());

    // `-t` status tag on boundary records is `?`.
    let tagged = run_libra_command(&["ls-files", "-o", "-t", "nested_nonempty"], root);
    assert_cli_success(&tagged, "ls-files -o -t nested_nonempty");
    assert_eq!(
        String::from_utf8_lossy(&tagged.stdout),
        "? nested_nonempty/\n"
    );

    // AC6: `-z` emits NUL-delimited boundary records.
    let nul_out = run_libra_command(
        &["ls-files", "-o", "-z", "nested_nonempty", "nested_empty"],
        root,
    );
    assert_cli_success(&nul_out, "ls-files -o -z");
    assert_eq!(nul_out.stdout, b"nested_empty/\0nested_nonempty/\0");

    // AC7: `--json` emits `FileEntry` with `status="other"`.
    let json_out = run_libra_command(&["--json", "ls-files", "-o", "nested_nonempty"], root);
    assert_cli_success(&json_out, "--json ls-files -o");
    let json_val: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse --json output");
    let arr = json_val["data"].as_array().expect("data array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["path"], "nested_nonempty/");
    assert_eq!(arr[0]["status"], "other");
    assert!(arr[0]["hash"].is_null());

    // AC8: `--machine` emits single-line JSON `FileEntry` with `status="other"`.
    let machine_out = run_libra_command(&["--machine", "ls-files", "-o", "nested_nonempty"], root);
    assert_cli_success(&machine_out, "--machine ls-files -o");
    let machine_text = String::from_utf8_lossy(&machine_out.stdout);
    let machine_lines: Vec<&str> = machine_text.lines().collect();
    assert_eq!(machine_lines.len(), 1);
    let machine_val: serde_json::Value =
        serde_json::from_str(machine_lines[0]).expect("parse --machine output");
    let marr = machine_val["data"].as_array().expect("machine data array");
    assert_eq!(marr.len(), 1);
    assert_eq!(marr[0]["path"], "nested_nonempty/");
    assert_eq!(marr[0]["status"], "other");
}

#[cfg(unix)]
#[test]
fn lf02_symlink_boundary() {
    use std::os::unix::fs::symlink;

    let scratch = tempdir().expect("create scratch dir");
    let outside = scratch.path().join("outside");
    let home = scratch.path().join("home");
    let root = scratch.path().join("repo");
    fs::create_dir_all(&outside).expect("create outside");
    fs::create_dir_all(&home).expect("create home");
    fs::create_dir_all(&root).expect("create repo");
    fs::write(outside.join("outside_secret.txt"), "secret\n").expect("write outside_secret.txt");

    let run_in_repo = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(&root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", scratch.path().join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", scratch.path().join("system.db"))
            .output()
            .expect("run libra")
    };

    assert_cli_success(&run_in_repo(&["init"]), "init");
    assert_cli_success(
        &run_in_repo(&["config", "user.name", "LF Tester"]),
        "user.name",
    );
    assert_cli_success(
        &run_in_repo(&["config", "user.email", "lf@example.com"]),
        "user.email",
    );
    fs::write(root.join("tracked.txt"), "ok\n").expect("write tracked.txt");
    assert_cli_success(&run_in_repo(&["add", "tracked.txt"]), "add");
    assert_cli_success(
        &run_in_repo(&["commit", "-m", "init", "--no-verify"]),
        "commit",
    );

    symlink(&outside, root.join("link_outside_dir")).expect("create dir symlink");
    symlink(
        outside.join("outside_secret.txt"),
        root.join("link_outside_file"),
    )
    .expect("create file symlink");

    for args in [
        vec!["ls-files", "-o"],
        vec!["ls-files", "-o", "--exclude-standard"],
        vec!["ls-files", "-o", "--directory"],
    ] {
        let out = run_in_repo(&args);
        assert_cli_success(&out, &format!("{args:?}"));
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec!["link_outside_dir", "link_outside_file"],
            "{args:?}: symlink to outside dir must not be followed"
        );
        assert!(
            !text.contains("outside_secret.txt"),
            "{args:?}: leaked outside file via symlink"
        );
    }
}

#[cfg(unix)]
#[test]
fn lf02_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("create repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "ok\n").expect("write tracked.txt");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    let locked = root.join("unreadable_dir");
    fs::create_dir_all(&locked).expect("create unreadable_dir");
    fs::write(locked.join("hidden.txt"), "x\n").expect("write hidden.txt");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    // Verify the test environment actually enforces EACCES (GC-LF-07: no silent skip).
    let probe_err = fs::read_dir(&locked);
    let out = run_libra_command(&["ls-files", "-o"], root);

    // Always restore permissions before assertions so tempdir cleanup succeeds.
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));

    assert!(
        probe_err.is_err(),
        "non-privileged environment required to construct EACCES fixture"
    );
    assert!(
        !out.status.success(),
        "ls-files -o must fail on unreadable directory; stdout={:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (_, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
}

#[test]
fn lf03_directory_contract() {
    let scratch = tempdir().expect("create lf03 scratch");
    let home = scratch.path().join("home");
    let root_buf = scratch.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&root_buf).unwrap();
    let root = root_buf.as_path();
    let run_in = |dir: &std::path::Path, args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(dir)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", scratch.path().join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", scratch.path().join("system.db"))
            .output()
            .expect("run libra")
    };

    assert_cli_success(&run_in(root, &["init"]), "init");
    assert_cli_success(
        &run_in(root, &["config", "user.name", "LF Tester"]),
        "user.name",
    );
    assert_cli_success(
        &run_in(root, &["config", "user.email", "lf@example.com"]),
        "user.email",
    );

    // Layout matching our Git 2.56.0 probes:
    // - part/tracked.txt (tracked), part/untracked.txt, part/sub_untracked/f.txt, part/sub_empty/
    // - untracked_dir/a.txt, untracked_dir/deep/b.txt
    // - empty_dir/
    // - nested_empty_parent/empty_child/
    // - only_ignored/x.log (ignored by *.log)
    // - ignored_dir/z.txt (ignored by ignored_dir/)
    // - wrap/nested_repo/.git + wrap/nested_repo/inner.txt
    // - d1/x/u1, d2/y/u2 (for wildcard pathspec matrix)
    fs::create_dir_all(root.join("part/sub_untracked")).unwrap();
    fs::create_dir_all(root.join("part/sub_empty")).unwrap();
    fs::create_dir_all(root.join("untracked_dir/deep")).unwrap();
    fs::create_dir_all(root.join("empty_dir")).unwrap();
    fs::create_dir_all(root.join("nested_empty_parent/empty_child")).unwrap();
    fs::create_dir_all(root.join("only_ignored")).unwrap();
    fs::create_dir_all(root.join("ignored_dir")).unwrap();
    fs::create_dir_all(root.join("d1/x")).unwrap();
    fs::create_dir_all(root.join("d2/y")).unwrap();

    fs::write(root.join("part/tracked.txt"), "t\n").unwrap();
    fs::write(root.join("part/untracked.txt"), "u1\n").unwrap();
    fs::write(root.join("part/sub_untracked/f.txt"), "u2\n").unwrap();
    fs::write(root.join("untracked_dir/a.txt"), "u3\n").unwrap();
    fs::write(root.join("untracked_dir/deep/b.txt"), "u4\n").unwrap();
    fs::write(root.join("only_ignored/x.log"), "ign\n").unwrap();
    fs::write(root.join("ignored_dir/z.txt"), "ign2\n").unwrap();
    fs::write(root.join("d1/x/u1"), "1\n").unwrap();
    fs::write(root.join("d2/y/u2"), "2\n").unwrap();

    let nested_repo = root.join("wrap/nested_repo");
    create_minimal_git_dir(&nested_repo.join(".git"));
    fs::write(nested_repo.join("inner.txt"), "nr\n").unwrap();

    fs::write(root.join(".gitignore"), "*.log\nignored_dir/\n").unwrap();
    assert_cli_success(
        &run_in(root, &["add", "part/tracked.txt", ".gitignore"]),
        "add tracked files",
    );
    assert_cli_success(
        &run_in(root, &["commit", "-m", "initial", "--no-verify"]),
        "commit initial",
    );

    let run_lines = |args: &[&str]| -> Vec<String> {
        let out = run_in(root, args);
        assert_cli_success(&out, &format!("{args:?}"));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(ToString::to_string)
            .collect()
    };

    // AC1 & AC2 & AC5: `-o --directory --exclude-standard` folds untracked dirs, keeps partially tracked expanded, never leaks nested repo internals.
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "--exclude-standard"]),
        vec![
            "d1/",
            "d2/",
            "empty_dir/",
            "nested_empty_parent/",
            "only_ignored/",
            "part/sub_empty/",
            "part/sub_untracked/",
            "part/untracked.txt",
            "untracked_dir/",
            "wrap/",
        ]
    );

    // AC3: `--no-empty-directory` suppresses empty dirs, nested empty dirs, and only-ignored dirs under `--exclude-standard`.
    assert_eq!(
        run_lines(&[
            "ls-files",
            "-o",
            "--directory",
            "--no-empty-directory",
            "--exclude-standard"
        ]),
        vec![
            "d1/",
            "d2/",
            "part/sub_untracked/",
            "part/untracked.txt",
            "untracked_dir/",
            "wrap/",
        ]
    );

    // AC3: `--no-empty-directory` without `--exclude-standard` keeps `only_ignored/` (its x.log is not ignored) while dropping `empty_dir/`, `nested_empty_parent/`, `part/sub_empty/`.
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "--no-empty-directory"]),
        vec![
            "d1/",
            "d2/",
            "ignored_dir/",
            "only_ignored/",
            "part/sub_untracked/",
            "part/untracked.txt",
            "untracked_dir/",
            "wrap/",
        ]
    );

    // AC3: `-i -o --directory --no-empty-directory --exclude-standard` collapses ignored dirs.
    assert_eq!(
        run_lines(&[
            "ls-files",
            "-i",
            "-o",
            "--directory",
            "--no-empty-directory",
            "--exclude-standard"
        ]),
        vec!["ignored_dir/", "only_ignored/"]
    );

    // AC4 & AC5: wildcard pathspecs match Git 2.56.0 golden output and never leak nested repo internals.
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "untracked*"]),
        vec!["untracked_dir/"]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "untracked_dir/*"]),
        vec!["untracked_dir/"]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "untracked_dir/a*"]),
        vec!["untracked_dir/a.txt"]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "d?"]),
        Vec::<String>::new()
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "d?/"]),
        vec!["d1/", "d2/"]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "*1"]),
        vec!["d1/x/u1"]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "*1/"]),
        vec!["d1/"]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "part/*"]),
        vec![
            "part/sub_empty/",
            "part/sub_untracked/",
            "part/untracked.txt"
        ]
    );
    assert_eq!(
        run_lines(&["ls-files", "-o", "--directory", "wrap/*"]),
        vec!["wrap/"]
    );
    // `*.txt` descends into regular dirs to match `.txt` files, but NEVER leaks `wrap/nested_repo/inner.txt`!
    assert_eq!(
        run_lines(&[
            "ls-files",
            "-o",
            "--directory",
            "--exclude-standard",
            "*.txt"
        ]),
        vec![
            "part/sub_untracked/f.txt",
            "part/untracked.txt",
            "untracked_dir/a.txt",
            "untracked_dir/deep/b.txt",
        ]
    );
    // `--error-unmatch` accepts wildcard collapse `untracked_dir/*`.
    assert_eq!(
        run_lines(&[
            "ls-files",
            "-o",
            "--directory",
            "--error-unmatch",
            "untracked_dir/*"
        ]),
        vec!["untracked_dir/"]
    );

    // Subdirectory cwd projection under `--directory` (`./` vs `--full-name`).
    let sub_out = run_in(
        &root.join("untracked_dir"),
        &["ls-files", "-o", "--directory", "--exclude-standard"],
    );
    assert_cli_success(&sub_out, "subdir -o --directory");
    assert_eq!(String::from_utf8_lossy(&sub_out.stdout), "./\n");
    let sub_full = run_in(
        &root.join("untracked_dir"),
        &[
            "ls-files",
            "-o",
            "--directory",
            "--full-name",
            "--exclude-standard",
        ],
    );
    assert_cli_success(&sub_full, "subdir -o --directory --full-name");
    assert_eq!(
        String::from_utf8_lossy(&sub_full.stdout),
        "untracked_dir/\n"
    );

    // AC6: `-z` emits NUL-separated folded directory records.
    let nul_out = run_in(
        root,
        &["ls-files", "-o", "--directory", "-z", "d1", "untracked_dir"],
    );
    assert_cli_success(&nul_out, "ls-files -o --directory -z");
    assert_eq!(nul_out.stdout, b"d1/\0untracked_dir/\0");

    // AC7: `-t` tags folded directory entries `?`, and `--json` emits `FileEntry` with `status="other"`.
    let tagged = run_in(
        root,
        &["ls-files", "-o", "--directory", "-t", "untracked_dir"],
    );
    assert_cli_success(&tagged, "ls-files -o --directory -t");
    assert_eq!(
        String::from_utf8_lossy(&tagged.stdout),
        "? untracked_dir/\n"
    );

    let json_out = run_in(
        root,
        &["--json", "ls-files", "-o", "--directory", "untracked_dir"],
    );
    assert_cli_success(&json_out, "--json ls-files -o --directory");
    let json_val: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse --json");
    let arr = json_val["data"].as_array().expect("data array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["path"], "untracked_dir/");
    assert_eq!(arr[0]["status"], "other");
    assert!(arr[0]["hash"].is_null());

    // AC8: `--machine` emits single-line JSON `FileEntry` with `status="other"`.
    let machine_out = run_in(
        root,
        &[
            "--machine",
            "ls-files",
            "-o",
            "--directory",
            "untracked_dir",
        ],
    );
    assert_cli_success(&machine_out, "--machine ls-files -o --directory");
    let machine_text = String::from_utf8_lossy(&machine_out.stdout);
    let machine_lines: Vec<&str> = machine_text.lines().collect();
    assert_eq!(machine_lines.len(), 1);
    let machine_val: serde_json::Value =
        serde_json::from_str(machine_lines[0]).expect("parse --machine");
    let marr = machine_val["data"].as_array().expect("machine data array");
    assert_eq!(marr.len(), 1);
    assert_eq!(marr[0]["path"], "untracked_dir/");
    assert_eq!(marr[0]["status"], "other");
}

#[test]
fn lf03_read_only() {
    use std::collections::BTreeMap;

    fn snapshot_tree(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        fn walk(
            base: &std::path::Path,
            dir: &std::path::Path,
            out: &mut BTreeMap<String, Vec<u8>>,
        ) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .expect("strip prefix")
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.ends_with(".lock")
                    || rel.ends_with("-wal")
                    || rel.ends_with("-shm")
                    || rel.ends_with("-journal")
                    || rel == ".libra/libra.db"
                    || rel == ".libra/libra.redb"
                    || rel.starts_with(".libra/redb/")
                    || rel.starts_with(".libra/object-index-repair-locks")
                {
                    continue;
                }
                if path.is_dir() {
                    walk(base, &path, out);
                } else if let Ok(bytes) = fs::read(&path) {
                    out.insert(rel, bytes);
                }
            }
        }
        walk(root, root, &mut out);
        out
    }

    let repo = setup_ls_files_repo();
    let root = repo.path();
    fs::create_dir_all(root.join("untracked_dir")).unwrap();
    fs::write(root.join("untracked_dir/f.txt"), "hi\n").unwrap();
    fs::create_dir_all(root.join("empty_dir")).unwrap();

    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let before = snapshot_tree(root);

    assert_cli_success(
        &run_libra_command(&["ls-files", "-o", "--directory"], root),
        "-o --directory",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "ls-files",
                "-o",
                "--directory",
                "--no-empty-directory",
                "--exclude-standard",
            ],
            root,
        ),
        "-o --directory --no-empty-directory --exclude-standard",
    );
    assert_cli_success(
        &run_libra_command(&["--json", "ls-files", "-o", "--directory"], root),
        "--json -o --directory",
    );
    assert_cli_success(
        &run_libra_command(&["--machine", "ls-files", "-o", "--directory"], root),
        "--machine -o --directory",
    );

    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let after = snapshot_tree(root);
    assert_eq!(refs_before, refs_after);
    assert_eq!(before, after);
}

#[test]
fn lf03_directory_all_ignored_collapses_without_descending() {
    let scratch = tempdir().expect("create lf03 ignored-collapse scratch");
    let home = scratch.path().join("home");
    let root_buf = scratch.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&root_buf).unwrap();
    let root = root_buf.as_path();
    let run_in = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", scratch.path().join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", scratch.path().join("system.db"))
            .output()
            .expect("run libra")
    };

    assert_cli_success(&run_in(&["init"]), "init");
    assert_cli_success(&run_in(&["config", "user.name", "LF Tester"]), "user.name");
    assert_cli_success(
        &run_in(&["config", "user.email", "lf@example.com"]),
        "user.email",
    );

    fs::write(root.join(".gitignore"), "*.ign\n").unwrap();
    assert_cli_success(&run_in(&["add", ".gitignore"]), "add .gitignore");
    assert_cli_success(
        &run_in(&["commit", "-m", "init", "--no-verify"]),
        "commit init",
    );

    // Directory containing ONLY ignored files (including a nested all-ignored subdir).
    fs::create_dir_all(root.join("dir/nested")).unwrap();
    fs::write(root.join("dir/ignored.ign"), "ignored\n").unwrap();
    fs::write(root.join("dir/nested/deep.ign"), "deep ignored\n").unwrap();

    // Mixed directory with both an ignored file and an unignored file must still descend under `-i`.
    fs::create_dir_all(root.join("mixed")).unwrap();
    fs::write(root.join("mixed/ignored.ign"), "mixed ignored\n").unwrap();
    fs::write(root.join("mixed/keep.txt"), "unignored\n").unwrap();

    let run_lines = |args: &[&str]| -> Vec<String> {
        let out = run_in(args);
        assert_cli_success(&out, &format!("{args:?}"));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(ToString::to_string)
            .collect()
    };

    // `-o --directory` (without `--no-empty-directory`) collapses `dir/` and never descends into `dir/ignored.ign`.
    let others_plain = run_lines(&["ls-files", "-o", "--directory"]);
    assert_eq!(others_plain, vec!["dir/", "mixed/"]);
    assert!(
        !others_plain
            .iter()
            .any(|l| l.starts_with("dir/") && l != "dir/"),
        "-o --directory must not emit children of collapsed dir/: {others_plain:?}"
    );

    // `-o --directory --exclude-standard` (without `--no-empty-directory`) collapses `dir/` only.
    let others_std = run_lines(&["ls-files", "-o", "--directory", "--exclude-standard"]);
    assert_eq!(others_std, vec!["dir/", "mixed/"]);

    // `-i -o --directory --exclude-standard` (without `--no-empty-directory`) collapses `dir/` ONLY
    // and must NOT also emit `dir/ignored.ign` or `dir/nested/deep.ign`.
    let ignored_collapsed =
        run_lines(&["ls-files", "-i", "-o", "--directory", "--exclude-standard"]);
    assert_eq!(ignored_collapsed, vec!["dir/", "mixed/ignored.ign"]);
    assert!(
        !ignored_collapsed
            .iter()
            .any(|l| l.starts_with("dir/") && l != "dir/"),
        "-i -o --directory --exclude-standard must not descend into collapsed dir/: {ignored_collapsed:?}"
    );
}

/// LF-04 (issues/542.md): `--exclude-per-directory=<file>` contract covering:
/// 1. Multi-level ancestor chain stacking & parent-directory dominance;
/// 2. Precedence `-x`/`-X` > `--exclude-per-directory` > `--exclude-standard`;
/// 3. CRLF line endings;
/// 4. Negation (`!`) within a file and from child over parent;
/// 5. Missing (`NotFound`), directory (`IsADirectory`), and unclosed `[`
///    rule files skipped cleanly without error (matching Git 2.56.0 probes).
#[test]
fn lf04_exclude_contract() {
    let run_lines = |root: &Path, args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, root);
        assert_cli_success(&out, &format!("{args:?}"));
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(ToString::to_string)
            .collect()
    };

    // 1. Stacked ancestor chain + CRLF + intra-file & cross-dir negation.
    {
        let repo = tempdir().unwrap();
        let root = repo.path();
        init_repo_via_cli(root);
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join(".ign"), b"*.log\r\n!keep.log\r\n*.bak\r\n").unwrap();
        fs::write(root.join("a/.ign"), b"*.tmp\r\n!*.bak\r\n").unwrap();
        fs::write(root.join("a/b/x.log"), "log\n").unwrap();
        fs::write(root.join("a/b/keep.log"), "keep\n").unwrap();
        fs::write(root.join("a/b/x.tmp"), "tmp\n").unwrap();
        fs::write(root.join("a/b/x.bak"), "bak\n").unwrap();
        fs::write(root.join("a/b/x.txt"), "txt\n").unwrap();

        let listed = run_lines(root, &["ls-files", "-o", "--exclude-per-directory=.ign"]);
        assert_eq!(
            listed,
            vec![".ign", "a/.ign", "a/b/keep.log", "a/b/x.bak", "a/b/x.txt",],
            "stacked per-directory rules with CRLF and negation must match Git golden"
        );

        // 2a. `-x` overrides per-directory (both re-including and excluding).
        let with_x_unignore = run_lines(
            root,
            &[
                "ls-files",
                "-o",
                "-x",
                "!*.log",
                "--exclude-per-directory=.ign",
            ],
        );
        assert_eq!(
            with_x_unignore,
            vec![
                ".ign",
                "a/.ign",
                "a/b/keep.log",
                "a/b/x.bak",
                "a/b/x.log",
                "a/b/x.txt",
            ]
        );

        let with_x_ignore = run_lines(
            root,
            &[
                "ls-files",
                "-o",
                "-x",
                "*.txt",
                "--exclude-per-directory=.ign",
            ],
        );
        assert_eq!(
            with_x_ignore,
            vec![".ign", "a/.ign", "a/b/keep.log", "a/b/x.bak"]
        );

        // 2b. `-X <file>` also overrides per-directory.
        let extra = root.join("extra.exc");
        fs::write(&extra, "!*.tmp\n").unwrap();
        let with_cap_x = run_lines(
            root,
            &[
                "ls-files",
                "-o",
                "-X",
                "extra.exc",
                "--exclude-per-directory=.ign",
            ],
        );
        assert_eq!(
            with_cap_x,
            vec![
                ".ign",
                "a/.ign",
                "a/b/keep.log",
                "a/b/x.bak",
                "a/b/x.tmp",
                "a/b/x.txt",
                "extra.exc",
            ]
        );
    }

    // 2c. Full 3-tier precedence: `-x` > `--exclude-per-directory` > `--exclude-standard`.
    {
        let repo = tempdir().unwrap();
        let root = repo.path();
        init_repo_via_cli(root);
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join(".libra/info/exclude"), "*.txt\n*.log\n").unwrap();
        fs::write(root.join("a/.ign"), "!*.txt\n").unwrap();
        fs::write(root.join("a/b/x.txt"), "txt\n").unwrap();
        fs::write(root.join("a/b/y.log"), "log\n").unwrap();
        fs::write(root.join("a/b/z.md"), "md\n").unwrap();

        let per_dir_over_std = run_lines(
            root,
            &[
                "ls-files",
                "-o",
                "--exclude-standard",
                "--exclude-per-directory=.ign",
            ],
        );
        assert_eq!(
            per_dir_over_std,
            vec!["a/.ign", "a/b/x.txt", "a/b/z.md"],
            "per-directory negation must override --exclude-standard"
        );

        let x_over_per_dir_and_std = run_lines(
            root,
            &[
                "ls-files",
                "-o",
                "-x",
                "*.txt",
                "--exclude-standard",
                "--exclude-per-directory=.ign",
            ],
        );
        assert_eq!(
            x_over_per_dir_and_std,
            vec!["a/.ign", "a/b/z.md"],
            "-x must override both --exclude-per-directory and --exclude-standard"
        );
    }

    // 3. Parent-directory dominance: excluded directory cannot be un-ignored from inside.
    {
        let repo = tempdir().unwrap();
        let root = repo.path();
        init_repo_via_cli(root);
        fs::create_dir_all(root.join("blocked/sub")).unwrap();
        fs::write(root.join(".ign"), "blocked/\n").unwrap();
        fs::write(root.join("blocked/.ign"), "!keep.txt\n").unwrap();
        fs::write(root.join("blocked/sub/keep.txt"), "hidden\n").unwrap();
        fs::write(root.join("visible.txt"), "ok\n").unwrap();

        let listed = run_lines(root, &["ls-files", "-o", "--exclude-per-directory=.ign"]);
        assert_eq!(
            listed,
            vec![".ign", "visible.txt"],
            "parent directory excluded in ancestor .ign must dominate deeper negation"
        );
    }

    // 4. Git non-error skips: missing file, directory named as rule file, and unclosed `[`.
    {
        let repo = tempdir().unwrap();
        let root = repo.path();
        init_repo_via_cli(root);
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("nested/file.txt"), "ok\n").unwrap();

        // Missing rule file -> exit 0, file listed.
        let missing = run_lines(root, &["ls-files", "-o", "--exclude-per-directory=.ignore"]);
        assert_eq!(missing, vec!["nested/file.txt"]);

        // Rule path is a directory -> exit 0, file listed.
        fs::create_dir_all(root.join("nested/.ignore")).unwrap();
        let is_dir = run_lines(root, &["ls-files", "-o", "--exclude-per-directory=.ignore"]);
        assert_eq!(is_dir, vec!["nested/file.txt"]);

        // Rule file with unclosed `[` plus a valid rule -> exit 0, invalid line skipped, valid rule honored.
        fs::write(root.join(".ignore"), "[unclosed\n*.log\n").unwrap();
        fs::write(root.join("nested/drop.log"), "drop\n").unwrap();
        let unclosed = run_lines(root, &["ls-files", "-o", "--exclude-per-directory=.ignore"]);
        assert_eq!(unclosed, vec![".ignore", "nested/file.txt"]);
    }
}

/// LF-04B (issues/542.md): fail-closed IO error handling for
/// `--exclude-per-directory`:
/// - AC1: unreadable (`EACCES`) rule file fails closed with `LBR-IO-001`.
/// - AC2: non-whitelisted IO errors (FIFO special file, oversized >16 MiB rule
///   file) fail closed without hanging or silently skipping.
#[test]
fn lf04b_error_fail_closed() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        struct ChmodRestore {
            path: std::path::PathBuf,
            mode: u32,
        }
        impl Drop for ChmodRestore {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
            }
        }

        // AC1: Unreadable (chmod 000) rule file at root and in subdir must fail closed.
        for rel_rule in [".ign", "sub/.ign"] {
            let repo = tempdir().expect("create repo tempdir");
            let root = repo.path();
            init_repo_via_cli(root);
            fs::create_dir_all(root.join("sub")).expect("create sub");
            fs::write(root.join("sub/file.txt"), "data\n").expect("write file");
            let rule_path = root.join(rel_rule);
            fs::write(&rule_path, "*.log\n").expect("write rule file");
            fs::set_permissions(&rule_path, fs::Permissions::from_mode(0o000))
                .expect("chmod 000 rule file");
            let _guard = ChmodRestore {
                path: rule_path.clone(),
                mode: 0o600,
            };

            // Verify this environment actually enforces EACCES (non-root).
            let probe = fs::File::open(&rule_path);
            assert!(
                probe.is_err(),
                "test requires non-privileged EACCES enforcement on {rel_rule}"
            );

            let out = run_libra_command(&["ls-files", "-o", "--exclude-per-directory=.ign"], root);
            assert!(
                !out.status.success(),
                "unreadable {rel_rule} must fail closed, stdout={}, stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-IO-001"),
                "unreadable {rel_rule} must report LBR-IO-001, got stderr:\n{stderr}"
            );
        }

        // AC2a: Non-regular FIFO at rule path must fail closed immediately without blocking.
        {
            use std::ffi::CString;

            let repo = tempdir().expect("create fifo repo tempdir");
            let root = repo.path();
            init_repo_via_cli(root);
            fs::write(root.join("file.txt"), "ok\n").expect("write file");
            let fifo_path = root.join(".ign");
            let c_fifo =
                CString::new(fifo_path.to_string_lossy().as_bytes()).expect("fifo path cstring");
            // SAFETY: c_fifo is a valid NUL-terminated path for mkfifo.
            let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

            let out = run_libra_command(&["ls-files", "-o", "--exclude-per-directory=.ign"], root);
            assert!(
                !out.status.success(),
                "FIFO rule file must fail closed without blocking, stdout={}, stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-IO-001"),
                "FIFO rule file must report LBR-IO-001, got stderr:\n{stderr}"
            );
        }
    }

    // AC2b: Oversized (>16 MiB) rule file must fail closed (using a sparse file).
    {
        let repo = tempdir().expect("create oversized repo tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        fs::write(root.join("file.txt"), "ok\n").expect("write file");
        let huge = fs::File::create(root.join(".ign")).expect("create .ign");
        huge.set_len(16 * 1024 * 1024 + 1)
            .expect("extend sparse .ign");
        drop(huge);

        let out = run_libra_command(&["ls-files", "-o", "--exclude-per-directory=.ign"], root);
        assert!(
            !out.status.success(),
            "oversized rule file must fail closed, stdout={}, stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-IO-001"),
            "oversized rule file must report LBR-IO-001, got stderr:\n{stderr}"
        );
    }
}

/// LF-04B (issues/542.md): filename grammar & worktree containment boundary for
/// `--exclude-per-directory`:
/// - AC3: non-single `Component::Normal` rule filenames rejected with `LBR-CLI-002`.
/// - AC4: symlink rule files (escaping outside worktree or any symlink under
///   strict no-follow containment) rejected fail-closed with `LBR-IO-001`.
#[test]
fn lf04b_containment_rejection() {
    // AC3: Reject any `--exclude-per-directory` value that is not a single `Component::Normal`.
    {
        let repo = tempdir().expect("create grammar repo tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        fs::write(root.join("file.txt"), "ok\n").expect("write file");

        for bad_name in [
            "",
            ".",
            "..",
            "/etc/passwd",
            "sub/.ign",
            "../.ign",
            "./.ign",
            ".ign/",
            "sub\\.ign",
        ] {
            let arg = format!("--exclude-per-directory={bad_name}");
            let out = run_libra_command(&["ls-files", "-o", &arg], root);
            assert!(
                !out.status.success(),
                "invalid rule filename {bad_name:?} must fail, stdout={}, stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-CLI-002"),
                "invalid rule filename {bad_name:?} must report LBR-CLI-002, got stderr:\n{stderr}"
            );
        }
    }

    // AC4: Symlink rule files pointing outside the worktree (root and subdir),
    // as well as in-worktree symlinks under no-follow containment, must fail closed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = tempdir().expect("create outside tempdir");
        let outside_rule = outside.path().join("outside.ign");
        fs::write(&outside_rule, "*.log\n").expect("write outside rule");

        // Root escaping symlink.
        {
            let repo = tempdir().expect("create root symlink repo");
            let root = repo.path();
            init_repo_via_cli(root);
            fs::write(root.join("app.log"), "log\n").expect("write app.log");
            symlink(&outside_rule, root.join(".ign")).expect("symlink outside rule at root");

            let out = run_libra_command(&["ls-files", "-o", "--exclude-per-directory=.ign"], root);
            assert!(
                !out.status.success(),
                "root symlink escaping worktree must fail closed, stdout={}, stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-IO-001"),
                "escaping root symlink must report LBR-IO-001, got stderr:\n{stderr}"
            );
        }

        // Subdirectory escaping symlink.
        {
            let repo = tempdir().expect("create subdir symlink repo");
            let root = repo.path();
            init_repo_via_cli(root);
            fs::create_dir_all(root.join("sub")).expect("create sub");
            fs::write(root.join("sub/app.log"), "log\n").expect("write sub/app.log");
            symlink(&outside_rule, root.join("sub/.ign")).expect("symlink outside rule in sub");

            let out = run_libra_command(&["ls-files", "-o", "--exclude-per-directory=.ign"], root);
            assert!(
                !out.status.success(),
                "subdir symlink escaping worktree must fail closed, stdout={}, stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-IO-001"),
                "escaping subdir symlink must report LBR-IO-001, got stderr:\n{stderr}"
            );
        }

        // In-worktree symlink also rejected fail-closed by no-follow containment.
        {
            let repo = tempdir().expect("create internal symlink repo");
            let root = repo.path();
            init_repo_via_cli(root);
            fs::write(root.join("rules.txt"), "*.log\n").expect("write rules.txt");
            fs::write(root.join("app.log"), "log\n").expect("write app.log");
            symlink(root.join("rules.txt"), root.join(".ign")).expect("symlink internal rule file");

            let out = run_libra_command(&["ls-files", "-o", "--exclude-per-directory=.ign"], root);
            assert!(
                !out.status.success(),
                "symlink rule file must fail closed under O_NOFOLLOW containment"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-IO-001"),
                "symlink rule file must report LBR-IO-001, got stderr:\n{stderr}"
            );
        }
    }
}

/// Helper building the LF-04A fixture in a dedicated `repo/` subdir with a
/// sibling `home/` dir so `--directory` listings never see `.libra-test-home/`.
fn setup_lf04a_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let scratch = tempdir().expect("create lf04a scratch");
    let home = scratch.path().join("home");
    let root = scratch.path().join("repo");
    fs::create_dir_all(&home).expect("create lf04a home");
    fs::create_dir_all(&root).expect("create lf04a repo");

    let run_in = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(&root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", scratch.path().join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", scratch.path().join("system.db"))
            .output()
            .expect("run libra")
    };

    assert_cli_success(&run_in(&["init"]), "init lf04a repo");

    for dir in [
        "a/b",
        "all_ign/sub",
        "mixed",
        "pure_dir/sub",
        "blocked/sub",
        "empty_dir",
        "tracked_dir/untracked_sub",
        "star_dir/sub",
    ] {
        fs::create_dir_all(root.join(dir)).expect("create lf04a dir");
    }

    fs::write(root.join(".ign"), "*.log\nblocked/\n").expect("write root .ign");
    fs::write(root.join("a/.ign"), "*.tmp\n!keep.log\n").expect("write a/.ign");
    fs::write(root.join("star_dir/.ign"), "*\n").expect("write star_dir/.ign");

    fs::write(root.join("a/b/x.log"), "a\n").expect("write a/b/x.log");
    fs::write(root.join("a/b/keep.log"), "a\n").expect("write a/b/keep.log");
    fs::write(root.join("a/b/x.tmp"), "a\n").expect("write a/b/x.tmp");
    fs::write(root.join("a/b/x.txt"), "a\n").expect("write a/b/x.txt");
    fs::write(root.join("all_ign/sub/only.log"), "a\n").expect("write all_ign/sub/only.log");
    fs::write(root.join("mixed/vis.txt"), "a\n").expect("write mixed/vis.txt");
    fs::write(root.join("mixed/hide.log"), "a\n").expect("write mixed/hide.log");
    fs::write(root.join("pure_dir/sub/vis.txt"), "a\n").expect("write pure_dir/sub/vis.txt");
    fs::write(root.join("blocked/sub/inside.txt"), "a\n").expect("write blocked/sub/inside.txt");
    fs::write(root.join("tracked_dir/tracked.txt"), "a\n").expect("write tracked.txt");
    fs::write(root.join("tracked_dir/untracked_sub/u.log"), "a\n").expect("write u.log");
    fs::write(root.join("tracked_dir/untracked_sub/u.txt"), "a\n").expect("write u.txt");
    fs::write(root.join("star_dir/sub/f.txt"), "a\n").expect("write star_dir/sub/f.txt");
    fs::write(root.join("t.log"), "tracked log\n").expect("write t.log");

    assert_cli_success(
        &run_in(&["add", "tracked_dir/tracked.txt", "t.log"]),
        "stage tracked files for lf04a",
    );

    (scratch, home, root)
}

fn run_lf04a_libra(scratch: &Path, home: &Path, root: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("LIBRA_CONFIG_GLOBAL_DB", scratch.join("global.db"))
        .env("LIBRA_CONFIG_SYSTEM_DB", scratch.join("system.db"))
        .output()
        .expect("run libra")
}

/// LF-04A AC1 (issues/542.md): `-i -o --exclude-per-directory=<file>` ignored
/// path set matches Git 2.56.0 golden across stacked dirs, negation,
/// parent-directory dominance, wildcard `*`, `-i -c`, `-z`, and JSON/machine.
#[test]
fn lf04a_ignored_contract() {
    let (scratch, home, root) = setup_lf04a_fixture();
    let run_in = |args: &[&str]| run_lf04a_libra(scratch.path(), &home, &root, args);

    let out = run_in(&["ls-files", "-i", "-o", "--exclude-per-directory=.ign"]);
    assert_cli_success(&out, "ls-files -i -o --exclude-per-directory=.ign");
    let expected = vec![
        "a/b/x.log".to_string(),
        "a/b/x.tmp".to_string(),
        "all_ign/sub/only.log".to_string(),
        "blocked/sub/inside.txt".to_string(),
        "mixed/hide.log".to_string(),
        "star_dir/.ign".to_string(),
        "star_dir/sub/f.txt".to_string(),
        "tracked_dir/untracked_sub/u.log".to_string(),
    ];
    assert_eq!(
        stdout_lines(&out),
        expected,
        "-i -o --exclude-per-directory=.ign must match Git 2.56.0 golden"
    );

    // `-i -c --exclude-per-directory=.ign` lists tracked files matching `.ign`.
    let cached_ign = run_in(&["ls-files", "-i", "-c", "--exclude-per-directory=.ign"]);
    assert_cli_success(&cached_ign, "ls-files -i -c --exclude-per-directory=.ign");
    assert_eq!(stdout_lines(&cached_ign), vec!["t.log".to_string()]);

    // `-z` NUL-delimited parity.
    let nul_out = run_in(&["ls-files", "-i", "-o", "-z", "--exclude-per-directory=.ign"]);
    assert_cli_success(&nul_out, "ls-files -i -o -z --exclude-per-directory=.ign");
    assert_eq!(stdout_nul_fields(&nul_out), expected);

    // `--json` and `--machine` parity (`status="other"`).
    for flag in ["--json", "--machine"] {
        let out = run_in(&[flag, "ls-files", "-i", "-o", "--exclude-per-directory=.ign"]);
        assert_cli_success(&out, &format!("{flag} -i -o --exclude-per-directory=.ign"));
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse json output");
        let rows = json["data"].as_array().expect("data array");
        let paths: Vec<String> = rows
            .iter()
            .map(|r| r["path"].as_str().expect("path").to_string())
            .collect();
        assert_eq!(paths, expected, "{flag} ignored paths must match text");
        assert!(
            rows.iter().all(|r| r["status"] == "other"),
            "{flag} ignored others rows must carry status=\"other\""
        );
    }
}

/// LF-04A AC2 (issues/542.md): `--exclude-per-directory=<file>` combined with
/// `--directory` (and `--no-empty-directory` / `-i -o` / pathspecs) preserves
/// LF-03 directory folding boundaries and matches Git 2.56.0 goldens.
#[test]
fn lf04a_directory_composition() {
    let (scratch, home, root) = setup_lf04a_fixture();
    let run_in = |args: &[&str]| run_lf04a_libra(scratch.path(), &home, &root, args);

    // 1. `-o --directory --exclude-per-directory=.ign` matches Git 2.56.0 golden.
    let dir_out = run_in(&[
        "ls-files",
        "-o",
        "--directory",
        "--exclude-per-directory=.ign",
    ]);
    assert_cli_success(&dir_out, "-o --directory --exclude-per-directory=.ign");
    assert_eq!(
        stdout_lines(&dir_out),
        vec![
            ".ign",
            "a/",
            "all_ign/",
            "empty_dir/",
            "mixed/",
            "pure_dir/",
            "star_dir/",
            "tracked_dir/untracked_sub/",
        ],
        "-o --directory --exclude-per-directory=.ign must collapse untracked dirs and drop excluded blocked/"
    );

    // 2. `-o --directory --no-empty-directory --exclude-per-directory=.ign` omits
    // empty dirs and dirs containing only per-directory-ignored files (`all_ign/`, `star_dir/`).
    let no_empty = run_in(&[
        "ls-files",
        "-o",
        "--directory",
        "--no-empty-directory",
        "--exclude-per-directory=.ign",
    ]);
    assert_cli_success(
        &no_empty,
        "-o --directory --no-empty-directory --exclude-per-directory=.ign",
    );
    assert_eq!(
        stdout_lines(&no_empty),
        vec![
            ".ign",
            "a/",
            "mixed/",
            "pure_dir/",
            "tracked_dir/untracked_sub/",
        ]
    );

    // 3. `-i -o --directory --exclude-per-directory=.ign` preserves LF-03 collapse
    // boundary: collapses `all_ign/`, `blocked/`, and `star_dir/` without descending,
    // while descending into mixed/partially-tracked dirs (`a/`, `mixed/`, `tracked_dir/`).
    let ign_dir = run_in(&[
        "ls-files",
        "-i",
        "-o",
        "--directory",
        "--exclude-per-directory=.ign",
    ]);
    assert_cli_success(&ign_dir, "-i -o --directory --exclude-per-directory=.ign");
    let ign_dir_lines = stdout_lines(&ign_dir);
    assert_eq!(
        ign_dir_lines,
        vec![
            "a/b/x.log",
            "a/b/x.tmp",
            "all_ign/",
            "blocked/",
            "mixed/hide.log",
            "star_dir/",
            "tracked_dir/untracked_sub/u.log",
        ],
        "-i -o --directory --exclude-per-directory must preserve LF-03 collapse boundaries"
    );

    // 4. Pathspec composition matches Git 2.56.0:
    //    - `a/*` matches collapsed directory `a/` with trailing slash;
    //    - `a/*.txt` does not collapse `a/` and still honors `a/.ign`.
    let ps_collapse = run_in(&[
        "ls-files",
        "-o",
        "--directory",
        "--exclude-per-directory=.ign",
        "a/*",
    ]);
    assert_cli_success(
        &ps_collapse,
        "-o --directory --exclude-per-directory=.ign a/*",
    );
    assert_eq!(stdout_lines(&ps_collapse), vec!["a/"]);

    let ps_files = run_in(&[
        "ls-files",
        "-o",
        "--directory",
        "--exclude-per-directory=.ign",
        "a/*.txt",
    ]);
    assert_cli_success(
        &ps_files,
        "-o --directory --exclude-per-directory=.ign a/*.txt",
    );
    assert_eq!(stdout_lines(&ps_files), vec!["a/b/x.txt"]);

    // 5. `--json` / `--machine` preserve `status="other"` on folded directory records.
    for flag in ["--json", "--machine"] {
        let out = run_in(&[
            flag,
            "ls-files",
            "-i",
            "-o",
            "--directory",
            "--exclude-per-directory=.ign",
        ]);
        assert_cli_success(&out, &format!("{flag} -i -o --directory"));
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse json output");
        let rows = json["data"].as_array().expect("data array");
        let paths: Vec<String> = rows
            .iter()
            .map(|r| r["path"].as_str().expect("path").to_string())
            .collect();
        assert_eq!(paths, ign_dir_lines);
        assert!(rows.iter().all(|r| r["status"] == "other"));
    }
}

/// Helper creating a repository with clean, modified, deleted, and 3-stage
/// merge-conflicted files for LF-05 `--deduplicate` tests.
fn setup_lf05_dedup_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create lf05 repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("clean.txt"), "base\n").expect("write clean");
    fs::write(root.join("conf.txt"), "base\n").expect("write conf");
    fs::write(root.join("del.txt"), "base\n").expect("write del");
    fs::write(root.join("mod.txt"), "base\n").expect("write mod");
    assert_cli_success(
        &run_libra_command(
            &["add", "clean.txt", "conf.txt", "del.txt", "mod.txt"],
            root,
        ),
        "add base files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch -c side",
    );
    fs::write(root.join("conf.txt"), "side\n").expect("write side conf");
    assert_cli_success(&run_libra_command(&["add", "conf.txt"], root), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], root),
        "commit side",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    fs::write(root.join("conf.txt"), "main\n").expect("write main conf");
    assert_cli_success(&run_libra_command(&["add", "conf.txt"], root), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], root),
        "commit main",
    );

    // Create a real merge conflict on `conf.txt` (stages 1, 2, 3).
    let merge = run_libra_command(&["merge", "side"], root);
    assert!(
        !merge.status.success(),
        "merge side must conflict on conf.txt"
    );

    // Create a deleted file and a modified file.
    fs::remove_file(root.join("del.txt")).expect("remove del.txt");
    fs::write(root.join("mod.txt"), "changed\n").expect("modify mod.txt");

    repo
}

/// LF-05 AC1–AC4 (issues/542.md): `--deduplicate` contract covering:
/// - AC1: `-d -m --deduplicate` suppresses duplicates and matches Git 2.56.0 golden;
/// - AC2: omitting `--deduplicate` preserves multi-filter / multi-stage duplicates;
/// - AC3: distinct paths are all retained under `--deduplicate`;
/// - AC4: conflict stages collapse in plain/`-d -m`/`-c -m`/`-v`/`--eol`, while
///   `-s`/`--stage`, `-u`/`--unmerged`, and `-t` keep all stages/tags (Git golden).
#[test]
fn lf05_dedup_contract() {
    let repo = setup_lf05_dedup_repo();
    let root = repo.path();

    // AC2: without `--deduplicate`, `-d -m` emits conflict stages (3x) and del (2x) + mod (1x).
    let dm_raw = run_libra_command(&["ls-files", "-d", "-m"], root);
    assert_cli_success(&dm_raw, "ls-files -d -m");
    assert_eq!(
        stdout_lines(&dm_raw),
        vec![
            "conf.txt", "conf.txt", "conf.txt", "del.txt", "del.txt", "mod.txt",
        ],
        "-d -m without --deduplicate must preserve Git multi-filter/stage duplicates"
    );

    // AC1 & AC3: `-d -m --deduplicate` deduplicates duplicates while keeping all distinct paths.
    let dm_dedup = run_libra_command(&["ls-files", "-d", "-m", "--deduplicate"], root);
    assert_cli_success(&dm_dedup, "ls-files -d -m --deduplicate");
    assert_eq!(
        stdout_lines(&dm_dedup),
        vec!["conf.txt", "del.txt", "mod.txt"],
        "-d -m --deduplicate must match Git 2.56.0 golden"
    );

    // `-c -m` without vs with `--deduplicate`.
    let cm_raw = run_libra_command(&["ls-files", "-c", "-m"], root);
    assert_cli_success(&cm_raw, "ls-files -c -m");
    assert!(
        stdout_lines(&cm_raw).len() > 4,
        "-c -m without --deduplicate must retain duplicate records"
    );
    let cm_dedup = run_libra_command(&["ls-files", "-c", "-m", "--deduplicate"], root);
    assert_cli_success(&cm_dedup, "ls-files -c -m --deduplicate");
    assert_eq!(
        stdout_lines(&cm_dedup),
        vec!["clean.txt", "conf.txt", "del.txt", "mod.txt"]
    );

    // AC4a: plain `ls-files` lists 3 conflict rows for `conf.txt`, while `--deduplicate` collapses to 1.
    let plain_raw = run_libra_command(&["ls-files"], root);
    assert_cli_success(&plain_raw, "ls-files plain");
    assert_eq!(
        stdout_lines(&plain_raw),
        vec![
            "clean.txt",
            "conf.txt",
            "conf.txt",
            "conf.txt",
            "del.txt",
            "mod.txt",
        ]
    );
    let plain_dedup = run_libra_command(&["ls-files", "--deduplicate"], root);
    assert_cli_success(&plain_dedup, "ls-files --deduplicate");
    assert_eq!(
        stdout_lines(&plain_dedup),
        vec!["clean.txt", "conf.txt", "del.txt", "mod.txt"]
    );

    // AC4b: `-s`, `--stage`, `-u`, and `-t` suppress `--deduplicate` (matching Git 2.56.0).
    for stage_flag in ["-s", "--stage"] {
        let out = run_libra_command(&["ls-files", stage_flag, "--deduplicate"], root);
        assert_cli_success(&out, &format!("ls-files {stage_flag} --deduplicate"));
        let conf_rows: Vec<String> = stdout_lines(&out)
            .into_iter()
            .filter(|l| l.ends_with("\tconf.txt"))
            .collect();
        assert_eq!(
            conf_rows.len(),
            3,
            "{stage_flag} --deduplicate must retain all 3 conflict stages: {conf_rows:?}"
        );
    }

    let unmerged_dedup = run_libra_command(&["ls-files", "-u", "--deduplicate"], root);
    assert_cli_success(&unmerged_dedup, "ls-files -u --deduplicate");
    assert_eq!(
        stdout_lines(&unmerged_dedup).len(),
        3,
        "-u --deduplicate must retain all 3 conflict stages"
    );

    let tagged_dedup = run_libra_command(&["ls-files", "-t", "-d", "-m", "--deduplicate"], root);
    assert_cli_success(&tagged_dedup, "ls-files -t -d -m --deduplicate");
    assert_eq!(
        stdout_lines(&tagged_dedup).len(),
        6,
        "-t --deduplicate must have no effect (retain all 6 tagged rows)"
    );

    // `-z` and pathspec composition with `--deduplicate`.
    let nul_dedup = run_libra_command(&["ls-files", "-d", "-m", "-z", "--deduplicate"], root);
    assert_cli_success(&nul_dedup, "ls-files -d -m -z --deduplicate");
    assert_eq!(
        stdout_nul_fields(&nul_dedup),
        vec!["conf.txt", "del.txt", "mod.txt"]
    );

    let ps_dedup = run_libra_command(&["ls-files", "-c", "-m", "--deduplicate", "mod.txt"], root);
    assert_cli_success(&ps_dedup, "ls-files -c -m --deduplicate mod.txt");
    assert_eq!(stdout_lines(&ps_dedup), vec!["mod.txt"]);
}

/// LF-05 AC5 & AC6 (issues/542.md): `--json` and `--machine` `data` envelopes
/// contain the exact same deduplicated path set as text output.
#[test]
fn lf05_machine_consistency() {
    let repo = setup_lf05_dedup_repo();
    let root = repo.path();

    let scenarios: &[(&[&str], Vec<&str>)] = &[
        (
            &["ls-files", "-d", "-m", "--deduplicate"],
            vec!["conf.txt", "del.txt", "mod.txt"],
        ),
        (
            &["ls-files", "-c", "-m", "--deduplicate"],
            vec!["clean.txt", "conf.txt", "del.txt", "mod.txt"],
        ),
        (
            &["ls-files", "--deduplicate"],
            vec!["clean.txt", "conf.txt", "del.txt", "mod.txt"],
        ),
    ];

    for (cmd_args, expected) in scenarios {
        let text_out = run_libra_command(cmd_args, root);
        assert_cli_success(&text_out, &format!("text {cmd_args:?}"));
        let text_paths = stdout_lines(&text_out);
        assert_eq!(text_paths, *expected);

        for mode_flag in ["--json", "--machine"] {
            let mut full_args = vec![mode_flag];
            full_args.extend_from_slice(cmd_args);
            let out = run_libra_command(&full_args, root);
            assert_cli_success(&out, &format!("{mode_flag} {cmd_args:?}"));
            let parsed: serde_json::Value =
                serde_json::from_slice(&out.stdout).expect("parse structured ls-files output");
            assert_eq!(parsed["ok"], true);
            assert_eq!(parsed["command"], "ls-files");
            let data = parsed["data"].as_array().expect("data array");
            let json_paths: Vec<String> = data
                .iter()
                .map(|row| row["path"].as_str().expect("row path").to_string())
                .collect();
            assert_eq!(
                json_paths, text_paths,
                "{mode_flag} data paths must match deduplicated text output for {cmd_args:?}"
            );
        }
    }

    // Verify `--machine` produces a single compact JSON line.
    let machine_out = run_libra_command(
        &["--machine", "ls-files", "-d", "-m", "--deduplicate"],
        root,
    );
    assert_cli_success(&machine_out, "--machine -d -m --deduplicate");
    let machine_text = String::from_utf8_lossy(&machine_out.stdout);
    assert_eq!(
        machine_text.lines().count(),
        1,
        "--machine output must be a single compact JSON line"
    );
}

// ---------------------------------------------------------------------------
// LF-06 & LF-06D (issues/542.md): `--format` bounded atom set, syntax errors,
// and object/stage metadata atoms
// ---------------------------------------------------------------------------

fn setup_lf06_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("alpha.txt"), "hello\n").unwrap();
    fs::write(root.join("sub/beta.txt"), "world\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(root.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    {
        fs::write(root.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
    }
    assert_cli_success(
        &run_libra_command(&["add", "alpha.txt", "sub/beta.txt", "run.sh"], root),
        "add lf06 files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "lf06 base"], root),
        "commit lf06 base",
    );
    repo
}

/// LF-06 AC1, AC2, AC3 (issues/542.md): `%(path)` matches Git byte-for-byte
/// (root, subdir, `--full-name`), `%x09` emits byte `0x09`, `%%` emits literal
/// `%`, and `-z` terminates each formatted record with NUL.
#[test]
fn lf06_core_contract() {
    let repo = setup_lf06_repo();
    let root = repo.path();

    // AC1: `%(path)` matches plain `ls-files` byte-for-byte from repo root.
    let plain = run_libra_command(&["ls-files"], root);
    assert_cli_success(&plain, "plain ls-files");
    let fmt_path = run_libra_command(&["ls-files", "--format=%(path)"], root);
    assert_cli_success(&fmt_path, "ls-files --format=%(path)");
    assert_eq!(
        fmt_path.stdout, plain.stdout,
        "%(path) must match default ls-files output byte-for-byte"
    );

    // AC1: `%(path)` respects cwd-relative display in subdirectory and `--full-name`.
    let sub_dir = root.join("sub");
    let fmt_sub = run_libra_command(&["ls-files", "--format=%(path)"], &sub_dir);
    assert_cli_success(&fmt_sub, "subdir --format=%(path)");
    assert_eq!(fmt_sub.stdout, b"beta.txt\n");

    let fmt_sub_full =
        run_libra_command(&["ls-files", "--full-name", "--format=%(path)"], &sub_dir);
    assert_cli_success(&fmt_sub_full, "subdir --full-name --format=%(path)");
    assert_eq!(fmt_sub_full.stdout, b"sub/beta.txt\n");

    // AC2: `%x09` emits raw byte 0x09 (TAB), `%x41` emits 'A', `%%` emits '%'.
    let fmt_tab = run_libra_command(
        &["ls-files", "--format=100%%%x09%x41%x09%(path)", "alpha.txt"],
        root,
    );
    assert_cli_success(&fmt_tab, "--format with %x09 and %%");
    assert_eq!(fmt_tab.stdout, b"100%\tA\talpha.txt\n");

    // AC3: `-z` terminates each formatted record with NUL (`0x00`).
    let fmt_z = run_libra_command(
        &[
            "ls-files",
            "-z",
            "--format=%(path)",
            "alpha.txt",
            "sub/beta.txt",
        ],
        root,
    );
    assert_cli_success(&fmt_z, "-z --format=%(path)");
    assert_eq!(fmt_z.stdout, b"alpha.txt\0sub/beta.txt\0");
}

/// LF-06 AC4 & AC5 (issues/542.md): unknown atoms (e.g. `%(unknown)`, `%()`)
/// and malformed `%` escapes fail before rendering with exit 128 and empty stdout.
#[test]
fn lf06_unknown_atom_stdout() {
    let repo = setup_lf06_repo();
    let root = repo.path();

    for bad_fmt in [
        "%(unknown)",
        "%()",
        "%(path) %(nope)",
        "%xZZ%(path)",
        "%x0",
        "%a%(path)",
        "%(path)%",
    ] {
        let arg = format!("--format={bad_fmt}");
        let out = run_libra_command(&["ls-files", &arg], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for {arg}, got status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "stdout must be empty on rejected {arg}, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// LF-06 AC6 & AC7 (issues/542.md): unclosed atoms (e.g. `%(path`) fail before
/// rendering with exit 128 and empty stdout.
#[test]
fn lf06_unclosed_atom_stdout() {
    let repo = setup_lf06_repo();
    let root = repo.path();

    for bad_fmt in ["%(path", "prefix-%(objectname", "%("] {
        let arg = format!("--format={bad_fmt}");
        let out = run_libra_command(&["ls-files", &arg], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for unclosed {arg}, got status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "stdout must be empty on unclosed {arg}, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// LF-06 read-only invariant: valid and invalid `--format` runs never mutate
/// `.libra` (index, objects, refs) or the working tree.
#[test]
fn lf06_read_only() {
    use std::collections::BTreeMap;

    fn snapshot_tree(base: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            let Ok(entries) = fs::read_dir(cur) else {
                return;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                let rel = p
                    .strip_prefix(base)
                    .expect("strip prefix")
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.starts_with(".libra-test-home")
                    || rel.ends_with(".lock")
                    || rel.ends_with("-wal")
                    || rel.ends_with("-shm")
                    || rel.ends_with("-journal")
                    || rel == ".libra/libra.db"
                    || rel == ".libra/libra.redb"
                    || rel.starts_with(".libra/redb/")
                    || rel.starts_with(".libra/object-index-repair-locks")
                {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.is_dir() {
                    walk(base, &p, out);
                } else if meta.is_file()
                    && let Ok(bytes) = fs::read(&p)
                {
                    out.insert(rel, bytes);
                }
            }
        }
        walk(base, base, &mut out);
        out
    }

    let repo = setup_lf06_repo();
    let root = repo.path();
    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let before = snapshot_tree(root);

    let ok_out = run_libra_command(
        &[
            "ls-files",
            "--format=%(objectmode) %(objectname) %(stage)%x09%(path)",
        ],
        root,
    );
    assert_cli_success(&ok_out, "valid --format");

    let bad_out = run_libra_command(&["ls-files", "--format=%(unknown)"], root);
    assert_eq!(bad_out.status.code(), Some(128));

    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let after = snapshot_tree(root);
    assert_eq!(
        refs_after, refs_before,
        "ls-files --format must not mutate refs"
    );
    assert_eq!(
        after, before,
        "ls-files --format must remain strictly read-only"
    );
}

/// LF-06D AC1, AC2, AC3 (issues/542.md): `%(objectmode)`, `%(objectname)`, and
/// `%(stage)` match Git / `--stage` output byte-for-byte across regular files,
/// executable modes, conflict stages 1/2/3, and `--abbrev`.
#[test]
fn lf06d_object_stage_atoms() {
    // Part 1: regular & executable files — exact TC-3393 parity between `--stage`
    // and `--format=%(objectmode) %(objectname) %(stage)%x09%(path)`.
    let repo = setup_lf06_repo();
    let root = repo.path();

    let stage_out = run_libra_command(&["ls-files", "--stage"], root);
    assert_cli_success(&stage_out, "ls-files --stage");

    let fmt_out = run_libra_command(
        &[
            "ls-files",
            "--format=%(objectmode) %(objectname) %(stage)%x09%(path)",
        ],
        root,
    );
    assert_cli_success(&fmt_out, "ls-files --format stage parity");
    assert_eq!(
        fmt_out.stdout, stage_out.stdout,
        "--format='%(objectmode) %(objectname) %(stage)%x09%(path)' must match --stage byte-for-byte"
    );

    // Individual atom checks + `--abbrev=8` on `%(objectname)`.
    let mode_out = run_libra_command(&["ls-files", "--format=%(objectmode)", "alpha.txt"], root);
    assert_cli_success(&mode_out, "%(objectmode) alpha.txt");
    assert_eq!(mode_out.stdout, b"100644\n");

    #[cfg(unix)]
    {
        let exec_mode = run_libra_command(&["ls-files", "--format=%(objectmode)", "run.sh"], root);
        assert_cli_success(&exec_mode, "%(objectmode) run.sh");
        assert_eq!(exec_mode.stdout, b"100755\n");
    }

    let full_oid = run_libra_command(&["ls-files", "--format=%(objectname)", "alpha.txt"], root);
    assert_cli_success(&full_oid, "%(objectname) alpha.txt");
    let full_oid_str = String::from_utf8_lossy(&full_oid.stdout).trim().to_string();
    assert!(
        full_oid_str.len() == 40 || full_oid_str.len() == 64,
        "expected full object hash, got: {full_oid_str}"
    );
    assert!(full_oid_str.bytes().all(|b| b.is_ascii_hexdigit()));

    let abbrev_oid = run_libra_command(
        &[
            "ls-files",
            "--abbrev=8",
            "--format=%(objectname)",
            "alpha.txt",
        ],
        root,
    );
    assert_cli_success(&abbrev_oid, "--abbrev=8 %(objectname)");
    assert_eq!(
        String::from_utf8_lossy(&abbrev_oid.stdout).trim(),
        &full_oid_str[..8]
    );

    // Part 2: conflict stages 1/2/3 in `%(stage)` also match `--stage` byte-for-byte.
    let conflict_repo = setup_lf05_dedup_repo();
    let croot = conflict_repo.path();
    let conflict_stage = run_libra_command(&["ls-files", "--stage", "conf.txt"], croot);
    assert_cli_success(&conflict_stage, "conflict --stage");
    let conflict_fmt = run_libra_command(
        &[
            "ls-files",
            "--format=%(objectmode) %(objectname) %(stage)%x09%(path)",
            "conf.txt",
        ],
        croot,
    );
    assert_cli_success(&conflict_fmt, "conflict --format");
    assert_eq!(
        conflict_fmt.stdout, conflict_stage.stdout,
        "conflict stages 1/2/3 must match --stage byte-for-byte"
    );

    let stages_only = run_libra_command(&["ls-files", "--format=%(stage)", "conf.txt"], croot);
    assert_cli_success(&stages_only, "%(stage) conf.txt");
    assert_eq!(stages_only.stdout, b"1\n2\n3\n");
}

// ---------------------------------------------------------------------------
// LF-06B & LF-06C (issues/542.md): `--format` filter combinations (`-d`/`-m`),
// CLI mutual-exclusion matrix (exit 129), and `--json`/`--machine` + stdout
// rejection contracts
// ---------------------------------------------------------------------------

fn setup_lf06b_filter_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("clean.txt"), "clean\n").unwrap();
    fs::write(root.join("mod.txt"), "mod-v1\n").unwrap();
    fs::write(root.join("del.txt"), "del-v1\n").unwrap();
    fs::write(root.join("sub/mod2.txt"), "mod2-v1\n").unwrap();
    fs::write(root.join("sub/del2.txt"), "del2-v1\n").unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "clean.txt",
                "mod.txt",
                "del.txt",
                "sub/mod2.txt",
                "sub/del2.txt",
            ],
            root,
        ),
        "add lf06b files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "lf06b base", "--no-verify"], root),
        "commit lf06b base",
    );
    fs::write(root.join("mod.txt"), "mod-v2\n").unwrap();
    fs::write(root.join("sub/mod2.txt"), "mod2-v2\n").unwrap();
    fs::remove_file(root.join("del.txt")).unwrap();
    fs::remove_file(root.join("sub/del2.txt")).unwrap();
    fs::write(root.join("untracked.txt"), "untracked\n").unwrap();
    repo
}

/// LF-06B AC1 (issues/542.md, TC-3346): `-d --format=%(path)` matches `-d`
/// golden output from repo root, subdirectory cwd, `--full-name`, `-z`, and
/// with object/stage format atoms.
#[test]
fn lf06b_deleted_format() {
    let repo = setup_lf06b_filter_repo();
    let root = repo.path();

    let plain_d = run_libra_command(&["ls-files", "-d"], root);
    assert_cli_success(&plain_d, "ls-files -d");
    let fmt_d = run_libra_command(&["ls-files", "-d", "--format=%(path)"], root);
    assert_cli_success(&fmt_d, "ls-files -d --format=%(path)");
    assert_eq!(fmt_d.stdout, plain_d.stdout);
    assert_eq!(fmt_d.stdout, b"del.txt\nsub/del2.txt\n");

    let sub_dir = root.join("sub");
    let fmt_sub = run_libra_command(&["ls-files", "-d", "--format=%(path)"], &sub_dir);
    assert_cli_success(&fmt_sub, "subdir -d --format=%(path)");
    assert_eq!(fmt_sub.stdout, b"del2.txt\n");

    let fmt_sub_full = run_libra_command(
        &["ls-files", "-d", "--full-name", "--format=%(path)"],
        &sub_dir,
    );
    assert_cli_success(&fmt_sub_full, "subdir -d --full-name --format=%(path)");
    assert_eq!(fmt_sub_full.stdout, b"sub/del2.txt\n");

    let fmt_z = run_libra_command(&["ls-files", "-d", "-z", "--format=%(path)"], root);
    assert_cli_success(&fmt_z, "-d -z --format=%(path)");
    assert_eq!(fmt_z.stdout, b"del.txt\0sub/del2.txt\0");

    let stage_d = run_libra_command(&["ls-files", "-d", "--stage"], root);
    assert_cli_success(&stage_d, "-d --stage");
    let fmt_stage_d = run_libra_command(
        &[
            "ls-files",
            "-d",
            "--format=%(objectmode) %(objectname) %(stage)%x09%(path)",
        ],
        root,
    );
    assert_cli_success(&fmt_stage_d, "-d --format stage atoms");
    assert_eq!(fmt_stage_d.stdout, stage_d.stdout);
}

/// LF-06B AC2 (issues/542.md, TC-3348): `-m --format=%(path)` matches `-m`
/// golden output from repo root, subdirectory cwd, `--full-name`, `-z`,
/// combined `-d -m`, and with object/stage format atoms.
#[test]
fn lf06b_modified_format() {
    let repo = setup_lf06b_filter_repo();
    let root = repo.path();

    let plain_m = run_libra_command(&["ls-files", "-m"], root);
    assert_cli_success(&plain_m, "ls-files -m");
    let fmt_m = run_libra_command(&["ls-files", "-m", "--format=%(path)"], root);
    assert_cli_success(&fmt_m, "ls-files -m --format=%(path)");
    assert_eq!(fmt_m.stdout, plain_m.stdout);
    assert_eq!(fmt_m.stdout, b"mod.txt\nsub/mod2.txt\n");

    let sub_dir = root.join("sub");
    let fmt_sub = run_libra_command(&["ls-files", "-m", "--format=%(path)"], &sub_dir);
    assert_cli_success(&fmt_sub, "subdir -m --format=%(path)");
    assert_eq!(fmt_sub.stdout, b"mod2.txt\n");

    let fmt_sub_full = run_libra_command(
        &["ls-files", "-m", "--full-name", "--format=%(path)"],
        &sub_dir,
    );
    assert_cli_success(&fmt_sub_full, "subdir -m --full-name --format=%(path)");
    assert_eq!(fmt_sub_full.stdout, b"sub/mod2.txt\n");

    let fmt_z = run_libra_command(&["ls-files", "-m", "-z", "--format=%(path)"], root);
    assert_cli_success(&fmt_z, "-m -z --format=%(path)");
    assert_eq!(fmt_z.stdout, b"mod.txt\0sub/mod2.txt\0");

    let stage_m = run_libra_command(&["ls-files", "-m", "--stage"], root);
    assert_cli_success(&stage_m, "-m --stage");
    let fmt_stage_m = run_libra_command(
        &[
            "ls-files",
            "-m",
            "--format=%(objectmode) %(objectname) %(stage)%x09%(path)",
        ],
        root,
    );
    assert_cli_success(&fmt_stage_m, "-m --format stage atoms");
    assert_eq!(fmt_stage_m.stdout, stage_m.stdout);

    // Combined `-d -m --format=%(path)` matches `-d -m` union output byte-for-byte.
    let plain_dm = run_libra_command(&["ls-files", "-d", "-m"], root);
    assert_cli_success(&plain_dm, "ls-files -d -m");
    let fmt_dm = run_libra_command(&["ls-files", "-d", "-m", "--format=%(path)"], root);
    assert_cli_success(&fmt_dm, "ls-files -d -m --format=%(path)");
    assert_eq!(fmt_dm.stdout, plain_dm.stdout);
}

/// LF-06B AC3–AC8 (issues/542.md): `--format` combined with `-s`, `--stage`,
/// `-o`/`--others`, `-t`, `--deduplicate`, or `--eol` is rejected BEFORE
/// collection with exit code 129.
#[test]
fn lf06b_incompatible_flags_exit() {
    let repo = setup_lf06b_filter_repo();
    let root = repo.path();

    for flag in [
        "-s",
        "--stage",
        "-o",
        "--others",
        "-t",
        "--deduplicate",
        "--eol",
    ] {
        let out = run_libra_command(&["ls-files", flag, "--format=%(path)"], root);
        assert_eq!(
            out.status.code(),
            Some(129),
            "expected exit 129 for --format combined with {flag}, got status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "expected LBR-CLI-002 for --format + {flag}, got stderr={stderr}"
        );
    }

    // Prove pre-collection rejection: corrupt `.libra/index` so index loading
    // would fail with LBR-REPO-002 / exit 128 if collection ran first.
    let corrupt_repo = setup_lf06_repo();
    let croot = corrupt_repo.path();
    fs::write(croot.join(".libra/index"), b"not-a-valid-index").unwrap();
    for flag in ["-s", "--stage", "-o", "-t", "--deduplicate", "--eol"] {
        let out = run_libra_command(&["ls-files", flag, "--format=%(path)"], croot);
        assert_eq!(
            out.status.code(),
            Some(129),
            "pre-collection check must reject {flag} + --format with exit 129 before Index::load, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// LF-06C AC1–AC4 (issues/542.md): `--format` combined with `--json` or
/// `--machine` is rejected before rendering with `LBR-CLI-002` and empty stdout.
#[test]
fn lf06c_json_machine_rejected() {
    let repo = setup_lf06b_filter_repo();
    let root = repo.path();

    for mode_flag in ["--json", "--machine"] {
        for extra in [
            vec!["ls-files", "--format=%(path)"],
            vec!["ls-files", "-d", "--format=%(path)"],
            vec!["ls-files", "-m", "--format=%(path)"],
        ] {
            let mut args = vec![mode_flag];
            args.extend_from_slice(&extra);
            let out = run_libra_command(&args, root);
            assert_eq!(
                out.status.code(),
                Some(129),
                "expected exit 129 for {args:?}, got status={:?}, stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.stdout.is_empty(),
                "stdout must be empty when {args:?} is rejected, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
            let (_, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(
                report.error_code, "LBR-CLI-002",
                "expected LBR-CLI-002 for {args:?}, got report={report:?}"
            );
            assert!(
                report.message.contains("--format cannot be combined"),
                "unexpected message for {args:?}: {}",
                report.message
            );
        }
    }
}

/// LF-06C AC5 (issues/542.md): every CLI mutual-exclusion rejection from LF-06B
/// (`-s`, `--stage`, `-o`, `-t`, `--deduplicate`, `--eol`) emits empty stdout.
#[test]
fn lf06c_incompatible_flags_stdout() {
    let repo = setup_lf06b_filter_repo();
    let root = repo.path();

    for flag in [
        "-s",
        "--stage",
        "-o",
        "--others",
        "-t",
        "--deduplicate",
        "--eol",
    ] {
        let out = run_libra_command(&["ls-files", flag, "--format=%(path)"], root);
        assert_eq!(
            out.status.code(),
            Some(129),
            "expected exit 129 for {flag} + --format"
        );
        assert!(
            out.stdout.is_empty(),
            "stdout must be empty when {flag} + --format is rejected, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

// ---------------------------------------------------------------------------
// Shared read-only persistent-state snapshot helper for LF-07 / LF-06A
// ---------------------------------------------------------------------------

fn snapshot_repo_persistent_state(base: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    use std::collections::BTreeMap;

    let mut out = BTreeMap::new();
    fn walk(base: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(cur) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let rel = p
                .strip_prefix(base)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            if rel.starts_with(".libra-test-home")
                || rel.ends_with(".lock")
                || rel.ends_with("-wal")
                || rel.ends_with("-shm")
                || rel.ends_with("-journal")
                || rel == ".libra/libra.db"
                || rel == ".libra/libra.redb"
                || rel.starts_with(".libra/redb/")
                || rel.starts_with(".libra/object-index-repair-locks")
            {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() {
                walk(base, &p, out);
            } else if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(&p) {
                    out.insert(
                        format!("symlink:{rel}"),
                        target.to_string_lossy().as_bytes().to_vec(),
                    );
                }
            } else if meta.is_file()
                && let Ok(bytes) = fs::read(&p)
            {
                out.insert(rel, bytes);
            }
        }
    }
    walk(base, base, &mut out);
    out
}

// ---------------------------------------------------------------------------
// LF-07 (issues/542.md): `--with-tree=<tree-ish>` read-only overlay
// ---------------------------------------------------------------------------

fn setup_lf07_repo(object_format: Option<&str>) -> tempfile::TempDir {
    let repo = tempdir().expect("lf07 repo");
    let root = repo.path();
    match object_format {
        Some(fmt) => super::init_repo_via_cli_with_format(root, fmt),
        None => init_repo_via_cli(root),
    }
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("dir/sub")).unwrap();
    fs::write(root.join("retained.txt"), "retained-v1\n").unwrap();
    fs::write(root.join("removed.txt"), "removed-v1\n").unwrap();
    fs::write(root.join("dir/keep.txt"), "keep-v1\n").unwrap();
    fs::write(root.join("dir/sub/nested.txt"), "nested-v1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(root.join("exec.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(root.join("exec.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    {
        fs::write(root.join("exec.sh"), "#!/bin/sh\necho hi\n").unwrap();
    }

    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "retained.txt",
                "removed.txt",
                "dir/keep.txt",
                "dir/sub/nested.txt",
                "exec.sh",
            ],
            root,
        ),
        "add lf07 base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "lf07 base", "--no-verify"], root),
        "commit lf07 base",
    );

    // Remove `removed.txt`, `dir/sub/nested.txt`, and `exec.sh` from index + worktree.
    assert_cli_success(
        &run_libra_command(
            &["rm", "removed.txt", "dir/sub/nested.txt", "exec.sh"],
            root,
        ),
        "rm lf07 paths",
    );
    // Modify and re-stage `retained.txt` so index OID differs from HEAD OID.
    fs::write(root.join("retained.txt"), "retained-v2-staged\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "retained.txt"], root),
        "stage retained v2",
    );
    // Stage a brand-new file absent from HEAD.
    fs::write(root.join("added.txt"), "added-v1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "added.txt"], root),
        "stage added",
    );
    repo
}

/// LF-07 AC1–AC6 (issues/542.md): `--with-tree=<tree-ish>` overlays paths
/// removed since `<tree-ish>` into listing and `--error-unmatch`, keeps index
/// OID for retained paths, respects subdir/pathspec/filters, and rejects
/// `-u`/`--unmerged`/`-s`/`--stage` with exit 128.
#[test]
fn lf07_overlay_contract() {
    let repo = setup_lf07_repo(None);
    let root = repo.path();

    // Plain `ls-files` only has the remaining staged entries.
    let plain = run_libra_command(&["ls-files"], root);
    assert_cli_success(&plain, "plain ls-files");
    assert_eq!(
        stdout_lines(&plain),
        vec!["added.txt", "dir/keep.txt", "retained.txt"]
    );

    // AC1: `--with-tree=HEAD` restores removed paths into the read-only listing.
    let with_head = run_libra_command(&["ls-files", "--with-tree=HEAD"], root);
    assert_cli_success(&with_head, "ls-files --with-tree=HEAD");
    assert_eq!(
        stdout_lines(&with_head),
        vec![
            "added.txt",
            "dir/keep.txt",
            "dir/sub/nested.txt",
            "exec.sh",
            "removed.txt",
            "retained.txt",
        ]
    );

    // Raw tree OID (`HEAD^{tree}`) yields byte-identical output.
    let tree_rev = run_libra_command(&["rev-parse", "HEAD^{tree}"], root);
    assert_cli_success(&tree_rev, "rev-parse HEAD^{tree}");
    let tree_oid = String::from_utf8_lossy(&tree_rev.stdout).trim().to_string();
    let with_tree_oid = run_libra_command(&["ls-files", &format!("--with-tree={tree_oid}")], root);
    assert_cli_success(&with_tree_oid, "ls-files --with-tree=<tree-oid>");
    assert_eq!(with_tree_oid.stdout, with_head.stdout);

    // AC2: `--error-unmatch` matches overlaid removed paths and exits 0.
    let unmatch_ok = run_libra_command(
        &[
            "ls-files",
            "--with-tree=HEAD",
            "--error-unmatch",
            "removed.txt",
            "dir/sub/nested.txt",
        ],
        root,
    );
    assert_cli_success(&unmatch_ok, "--with-tree=HEAD --error-unmatch removed");
    assert_eq!(
        stdout_lines(&unmatch_ok),
        vec!["dir/sub/nested.txt", "removed.txt"]
    );

    // Unmatched pathspec still prints matched overlaid paths first, then exits 1.
    let unmatch_partial = run_libra_command(
        &[
            "ls-files",
            "--with-tree=HEAD",
            "--error-unmatch",
            "removed.txt",
            "still-missing.txt",
        ],
        root,
    );
    assert_eq!(unmatch_partial.status.code(), Some(1));
    assert_eq!(stdout_lines(&unmatch_partial), vec!["removed.txt"]);

    // AC3: for retained path `retained.txt`, `%(objectname)` uses the INDEX OID
    // (NOT HEAD's OID), while overlaid `removed.txt` uses HEAD's OID at stage 1.
    let index_retained_oid = String::from_utf8_lossy(
        &run_libra_command(
            &["ls-files", "--format=%(objectname)", "retained.txt"],
            root,
        )
        .stdout,
    )
    .trim()
    .to_string();
    let head_retained_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:retained.txt"], root).stdout,
    )
    .trim()
    .to_string();
    let head_removed_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:removed.txt"], root).stdout,
    )
    .trim()
    .to_string();
    assert_ne!(
        index_retained_oid, head_retained_oid,
        "precondition: staged retained.txt OID must differ from HEAD"
    );

    let fmt_out = run_libra_command(
        &[
            "ls-files",
            "--with-tree=HEAD",
            "--format=%(objectmode) %(objectname) %(stage) %(path)",
            "retained.txt",
            "removed.txt",
            "exec.sh",
        ],
        root,
    );
    assert_cli_success(&fmt_out, "--with-tree=HEAD --format");
    let fmt_lines = stdout_lines(&fmt_out);
    assert!(
        fmt_lines.contains(&format!("100644 {index_retained_oid} 0 retained.txt")),
        "retained path must keep index OID and stage 0: {fmt_lines:?}"
    );
    assert!(
        fmt_lines.contains(&format!("100644 {head_removed_oid} 1 removed.txt")),
        "overlaid removed path must use tree OID at stage 1: {fmt_lines:?}"
    );
    #[cfg(unix)]
    assert!(
        fmt_lines
            .iter()
            .any(|l| l.starts_with("100755 ") && l.ends_with(" 1 exec.sh")),
        "overlaid executable file must preserve 100755 mode: {fmt_lines:?}"
    );

    // Subdir cwd & pathspec work identically to Git.
    let sub_out = run_libra_command(&["ls-files", "--with-tree=HEAD"], &root.join("dir"));
    assert_cli_success(&sub_out, "subdir --with-tree=HEAD");
    assert_eq!(stdout_lines(&sub_out), vec!["keep.txt", "sub/nested.txt"]);

    let ps_out = run_libra_command(&["ls-files", "--with-tree=HEAD", "dir/"], root);
    assert_cli_success(&ps_out, "pathspec dir/ --with-tree=HEAD");
    assert_eq!(
        stdout_lines(&ps_out),
        vec!["dir/keep.txt", "dir/sub/nested.txt"]
    );

    // `-d` sees overlaid removed paths as deleted from worktree.
    let del_out = run_libra_command(&["ls-files", "--with-tree=HEAD", "-d"], root);
    assert_cli_success(&del_out, "--with-tree=HEAD -d");
    assert_eq!(
        stdout_lines(&del_out),
        vec!["dir/sub/nested.txt", "exec.sh", "removed.txt"]
    );

    // AC4, AC5, AC6: `--with-tree=HEAD` combined with `-u`/`--unmerged`/`-s`/`--stage`
    // is rejected with exit 128 and empty stdout.
    for incompatible in ["-u", "--unmerged", "-s", "--stage"] {
        let out = run_libra_command(&["ls-files", "--with-tree=HEAD", incompatible], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for --with-tree=HEAD {incompatible}, got status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "stdout must be empty for rejected --with-tree=HEAD {incompatible}, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// LF-07 read-only gate (SHA-1): `--with-tree` never mutates index, objects,
/// refs, or worktree.
#[test]
fn lf07_sha1_read_only() {
    let repo = setup_lf07_repo(None);
    let root = repo.path();

    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let before = snapshot_repo_persistent_state(root);

    assert_cli_success(
        &run_libra_command(&["ls-files", "--with-tree=HEAD"], root),
        "sha1 --with-tree=HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "ls-files",
                "--with-tree=HEAD",
                "--error-unmatch",
                "removed.txt",
            ],
            root,
        ),
        "sha1 --with-tree=HEAD --error-unmatch",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "ls-files",
                "--with-tree=HEAD",
                "--format=%(objectname) %(path)",
            ],
            root,
        ),
        "sha1 --with-tree=HEAD --format",
    );
    let rejected = run_libra_command(&["ls-files", "--with-tree=HEAD", "-u"], root);
    assert_eq!(rejected.status.code(), Some(128));

    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let after = snapshot_repo_persistent_state(root);
    assert_eq!(
        refs_after, refs_before,
        "--with-tree must not mutate refs (SHA-1)"
    );
    assert_eq!(
        after, before,
        "--with-tree must remain strictly read-only (SHA-1)"
    );
}

/// LF-07 AC7 & AC8 (issues/542.md): SHA-256 repository resolves objects by
/// SHA-256 hash kind and leaves persistent state completely untouched.
#[test]
fn lf07_sha256_read_only() {
    let repo = setup_lf07_repo(Some("sha256"));
    let root = repo.path();

    let tree_rev = run_libra_command(&["rev-parse", "HEAD^{tree}"], root);
    assert_cli_success(&tree_rev, "sha256 rev-parse HEAD^{tree}");
    let tree_oid = String::from_utf8_lossy(&tree_rev.stdout).trim().to_string();
    assert_eq!(
        tree_oid.len(),
        64,
        "SHA-256 tree OID must be 64 hex chars, got: {tree_oid}"
    );

    let index_retained_oid = String::from_utf8_lossy(
        &run_libra_command(
            &["ls-files", "--format=%(objectname)", "retained.txt"],
            root,
        )
        .stdout,
    )
    .trim()
    .to_string();
    let head_retained_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:retained.txt"], root).stdout,
    )
    .trim()
    .to_string();
    let head_removed_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:removed.txt"], root).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(index_retained_oid.len(), 64);
    assert_eq!(head_removed_oid.len(), 64);
    assert_ne!(index_retained_oid, head_retained_oid);

    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let before = snapshot_repo_persistent_state(root);

    let by_head = run_libra_command(&["ls-files", "--with-tree=HEAD"], root);
    assert_cli_success(&by_head, "sha256 --with-tree=HEAD");
    assert_eq!(
        stdout_lines(&by_head),
        vec![
            "added.txt",
            "dir/keep.txt",
            "dir/sub/nested.txt",
            "exec.sh",
            "removed.txt",
            "retained.txt",
        ]
    );

    let by_oid = run_libra_command(&["ls-files", &format!("--with-tree={tree_oid}")], root);
    assert_cli_success(&by_oid, "sha256 --with-tree=<oid>");
    assert_eq!(by_oid.stdout, by_head.stdout);

    let fmt_out = run_libra_command(
        &[
            "ls-files",
            "--with-tree=HEAD",
            "--format=%(objectname) %(stage) %(path)",
            "retained.txt",
            "removed.txt",
        ],
        root,
    );
    assert_cli_success(&fmt_out, "sha256 --with-tree=HEAD --format");
    assert_eq!(
        stdout_lines(&fmt_out),
        vec![
            format!("{head_removed_oid} 1 removed.txt"),
            format!("{index_retained_oid} 0 retained.txt"),
        ]
    );

    let unmatch = run_libra_command(
        &[
            "ls-files",
            "--with-tree=HEAD",
            "--error-unmatch",
            "removed.txt",
        ],
        root,
    );
    assert_cli_success(&unmatch, "sha256 --with-tree=HEAD --error-unmatch");
    assert_eq!(stdout_lines(&unmatch), vec!["removed.txt"]);

    let rejected = run_libra_command(&["ls-files", "--with-tree=HEAD", "-s"], root);
    assert_eq!(rejected.status.code(), Some(128));
    assert!(rejected.stdout.is_empty());

    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let after = snapshot_repo_persistent_state(root);
    assert_eq!(
        refs_after, refs_before,
        "--with-tree must not mutate refs (SHA-256)"
    );
    assert_eq!(
        after, before,
        "--with-tree must remain strictly read-only (SHA-256)"
    );
}

/// LF-07 error gate (issues/542.md): invalid/missing tree-ish, non-tree object,
/// and missing/corrupt subtree objects fail closed with non-zero exit and empty
/// stdout (never leaking a partial overlaid listing).
#[test]
fn lf07_missing_object() {
    let repo = setup_lf07_repo(None);
    let root = repo.path();

    let blob_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:removed.txt"], root).stdout,
    )
    .trim()
    .to_string();

    for bad_spec in [
        "nonexistent-ref",
        "0000000000000000000000000000000000000000",
        blob_oid.as_str(),
    ] {
        let out = run_libra_command(&["ls-files", &format!("--with-tree={bad_spec}")], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for --with-tree={bad_spec}, got status={:?}, stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "stdout must be empty for --with-tree={bad_spec}, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // Corrupt a nested subtree object (`HEAD:dir/sub`) so tree expansion fails
    // mid-traversal; stdout must remain completely empty (no partial list).
    let sub_tree_rev = run_libra_command(&["rev-parse", "HEAD:dir/sub"], root);
    assert_cli_success(&sub_tree_rev, "rev-parse HEAD:dir/sub");
    let sub_tree_oid = String::from_utf8_lossy(&sub_tree_rev.stdout)
        .trim()
        .to_string();
    let loose_obj = root
        .join(".libra/objects")
        .join(&sub_tree_oid[..2])
        .join(&sub_tree_oid[2..]);
    assert!(
        loose_obj.exists(),
        "expected loose subtree object at {}",
        loose_obj.display()
    );
    fs::remove_file(&loose_obj).expect("remove loose subtree object");

    let missing_sub = run_libra_command(&["ls-files", "--with-tree=HEAD"], root);
    assert_eq!(
        missing_sub.status.code(),
        Some(128),
        "missing subtree must fail with exit 128, stderr={}",
        String::from_utf8_lossy(&missing_sub.stderr)
    );
    assert!(
        missing_sub.stdout.is_empty(),
        "missing subtree must not emit partial stdout, got: {:?}",
        String::from_utf8_lossy(&missing_sub.stdout)
    );
}

// ---------------------------------------------------------------------------
// LF-10 & LF-06A (issues/542.md): `--eol` attribute column and EOL format atoms
// ---------------------------------------------------------------------------

fn setup_lf10_eol_attr_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("lf10 repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(
        root.join(".gitattributes"),
        "\
a_text_lf.txt text eol=lf
b_text_crlf.txt text eol=crlf
c_text.txt text
d_auto.txt text=auto
e_auto_lf.txt text=auto eol=lf
f_auto_crlf.txt text=auto eol=crlf
g_ntext.txt -text
h_ntext_lf.txt -text eol=lf
i_only_lf.txt eol=lf
j_binary.bin binary
k_unspec.txt !text
l_crlf_input.txt crlf=input
m_info_override.txt -text
",
    )
    .unwrap();
    fs::write(root.join("sub/.gitattributes"), "*.txt text eol=crlf\n").unwrap();
    fs::create_dir_all(root.join(".libra/info")).unwrap();
    fs::write(
        root.join(".libra/info/attributes"),
        "m_info_override.txt text eol=lf\n",
    )
    .unwrap();

    for name in [
        "a_text_lf.txt",
        "b_text_crlf.txt",
        "c_text.txt",
        "d_auto.txt",
        "e_auto_lf.txt",
        "f_auto_crlf.txt",
        "g_ntext.txt",
        "h_ntext_lf.txt",
        "i_only_lf.txt",
        "k_unspec.txt",
        "l_crlf_input.txt",
        "m_info_override.txt",
        "n_no_rule.txt",
    ] {
        fs::write(root.join(name), b"line1\nline2\n").unwrap();
    }
    fs::write(root.join("j_binary.bin"), b"\x00\x01\x02\n").unwrap();
    fs::write(root.join("raw_crlf.dat"), b"x\r\ny\r\n").unwrap();
    fs::write(root.join("sub/crlf.txt"), b"x\r\ny\r\n").unwrap();
    fs::write(root.join("sub/mixed.txt"), b"x\ny\r\n").unwrap();
    fs::write(root.join("sub/none.txt"), b"noeol").unwrap();

    assert_cli_success(&run_libra_command(&["add", "."], root), "add lf10 files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "lf10 base", "--no-verify"], root),
        "commit lf10 base",
    );

    // Diverge index vs worktree for `c_text.txt` (LF in index, CRLF in worktree)
    // and delete `n_no_rule.txt` from worktree (LF in index, empty in worktree).
    fs::write(root.join("c_text.txt"), b"line1\r\nline2\r\n").unwrap();
    fs::remove_file(root.join("n_no_rule.txt")).unwrap();
    repo
}

/// LF-10 AC1–AC6 (issues/542.md): `ls-files --eol` populates `attr/` for
/// `text eol=lf`, bare `text`, `-text`, `binary`, `text=auto`, `eol=lf`,
/// unset/unspecified, subdir `.gitattributes`, and `.libra/info/attributes`
/// while preserving `i/` and `w/` classifications byte-for-byte with Git 2.56.0.
#[test]
fn lf10_eol_attribute_states() {
    let repo = setup_lf10_eol_attr_repo();
    let root = repo.path();

    let out = run_libra_command(&["ls-files", "--eol"], root);
    assert_cli_success(&out, "ls-files --eol");
    let text = String::from_utf8_lossy(&out.stdout);

    let expected_rows: &[(&str, &str, &str, &str)] = &[
        ("a_text_lf.txt", "lf", "lf", "text eol=lf"),
        ("b_text_crlf.txt", "lf", "lf", "text eol=crlf"),
        ("c_text.txt", "lf", "crlf", "text"),
        ("d_auto.txt", "lf", "lf", "text=auto"),
        ("e_auto_lf.txt", "lf", "lf", "text=auto eol=lf"),
        ("f_auto_crlf.txt", "lf", "lf", "text=auto eol=crlf"),
        ("g_ntext.txt", "lf", "lf", "-text"),
        ("h_ntext_lf.txt", "lf", "lf", "-text"),
        ("i_only_lf.txt", "lf", "lf", "text eol=lf"),
        ("j_binary.bin", "-text", "-text", "-text"),
        ("k_unspec.txt", "lf", "lf", ""),
        ("l_crlf_input.txt", "lf", "lf", "text eol=lf"),
        ("m_info_override.txt", "lf", "lf", "text eol=lf"),
        ("n_no_rule.txt", "lf", "", ""),
        ("raw_crlf.dat", "crlf", "crlf", ""),
        ("sub/crlf.txt", "lf", "crlf", "text eol=crlf"),
        ("sub/mixed.txt", "lf", "mixed", "text eol=crlf"),
        ("sub/none.txt", "none", "none", "text eol=crlf"),
    ];
    for (path, i_eol, w_eol, attr) in expected_rows {
        let expected = format!("i/{i_eol:<5} w/{w_eol:<5} attr/{attr:<17}\t{path}");
        assert!(
            text.lines().any(|line| line == expected),
            "expected line {expected:?} in:\n{text}"
        );
    }

    // `-t --eol` keeps status tag before `i/ w/ attr/` column.
    let tagged = run_libra_command(&["ls-files", "-t", "--eol", "a_text_lf.txt"], root);
    assert_cli_success(&tagged, "ls-files -t --eol");
    assert_eq!(
        String::from_utf8_lossy(&tagged.stdout),
        format!(
            "H i/{:<5} w/{:<5} attr/{:<17}\ta_text_lf.txt\n",
            "lf", "lf", "text eol=lf"
        )
    );
}

/// LF-10 AC7 (issues/542.md): `-s --eol` and `--stage --eol` render the
/// populated `attr/` column immediately after the stage header and before the path.
#[test]
fn lf10_stage_eol_attributes() {
    let repo = setup_lf10_eol_attr_repo();
    let root = repo.path();

    for flag in ["-s", "--stage"] {
        let out = run_libra_command(
            &[
                "ls-files",
                flag,
                "--eol",
                "a_text_lf.txt",
                "g_ntext.txt",
                "k_unspec.txt",
            ],
            root,
        );
        assert_cli_success(&out, &format!("ls-files {flag} --eol"));
        let lines = stdout_lines(&out);
        assert_eq!(lines.len(), 3, "expected 3 lines, got: {lines:?}");
        assert!(
            lines[0].ends_with(&format!(
                "\ti/{:<5} w/{:<5} attr/{:<17}\ta_text_lf.txt",
                "lf", "lf", "text eol=lf"
            )),
            "unexpected {flag} --eol line 0: {:?}",
            lines[0]
        );
        assert!(
            lines[1].ends_with(&format!(
                "\ti/{:<5} w/{:<5} attr/{:<17}\tg_ntext.txt",
                "lf", "lf", "-text"
            )),
            "unexpected {flag} --eol line 1: {:?}",
            lines[1]
        );
        assert!(
            lines[2].ends_with(&format!(
                "\ti/{:<5} w/{:<5} attr/{:<17}\tk_unspec.txt",
                "lf", "lf", ""
            )),
            "unexpected {flag} --eol line 2: {:?}",
            lines[2]
        );
    }
}

/// Normalize `--eol` output per upstream `TC-3395.md:18`:
/// `sed -e 's/\t/ /g' -e 's/  */ /g'`.
fn normalize_tc3395_eol_output(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let mut prev_space = false;
        for ch in body.chars() {
            let mapped = if ch == '\t' { ' ' } else { ch };
            if mapped == ' ' {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(mapped);
                prev_space = false;
            }
        }
        out.push_str(nl);
    }
    out
}

/// LF-06A AC1–AC5 (issues/542.md, TC-3395): `%(eolinfo:index)`,
/// `%(eolinfo:worktree)`, and `%(eolattr)` match Git 2.56.0 golden output,
/// preserve internal single spaces (`text eol=lf`), match normalized `--eol`
/// byte-for-byte, and safely handle missing/unreadable/symlink/directory/FIFO
/// worktree paths without escaping or hanging.
#[test]
fn lf06a_eol_contract() {
    let repo = setup_lf10_eol_attr_repo();
    let root = repo.path();

    // AC4: `%(eolattr)` preserves the internal single space in `text eol=lf`.
    let attr_only = run_libra_command(&["ls-files", "--format=%(eolattr)", "a_text_lf.txt"], root);
    assert_cli_success(&attr_only, "--format=%(eolattr) a_text_lf.txt");
    assert_eq!(attr_only.stdout, b"text eol=lf\n");

    // AC1, AC2, AC3, AC5: exact TC-3395 parity between normalized `--eol` and
    // `--format="i/%(eolinfo:index) w/%(eolinfo:worktree) attr/%(eolattr) %(path)"`.
    let eol_out = run_libra_command(&["ls-files", "--eol"], root);
    assert_cli_success(&eol_out, "ls-files --eol");
    let fmt_out = run_libra_command(
        &[
            "ls-files",
            "--format=i/%(eolinfo:index) w/%(eolinfo:worktree) attr/%(eolattr) %(path)",
        ],
        root,
    );
    assert_cli_success(&fmt_out, "ls-files --format eol atoms");
    assert_eq!(
        normalize_tc3395_eol_output(&eol_out.stdout),
        String::from_utf8_lossy(&fmt_out.stdout),
        "normalized --eol must match --format EOL output byte-for-byte (TC-3395)"
    );

    // Repeated atoms in a single format string reuse cached per-entry values consistently.
    let dup_atoms = run_libra_command(
        &[
            "ls-files",
            "--format=%(eolinfo:index)|%(eolinfo:index)|%(eolinfo:worktree)|%(eolinfo:worktree)|%(eolattr)|%(eolattr)",
            "c_text.txt",
        ],
        root,
    );
    assert_cli_success(&dup_atoms, "repeated eol atoms");
    assert_eq!(dup_atoms.stdout, b"lf|lf|crlf|crlf|text|text\n");

    // Invalid eolinfo / eolattr variants fail closed with exit 128 and empty stdout.
    for bad in [
        "%(eolinfo)",
        "%(eolinfo:)",
        "%(eolinfo:bad)",
        "%(eolattr:bad)",
    ] {
        let out = run_libra_command(&["ls-files", &format!("--format={bad}")], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for {bad}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "stdout must be empty for {bad}");
    }

    // Safety cases: missing file, directory replacement, symlink, unreadable file, FIFO.
    // Missing worktree file (`n_no_rule.txt`) -> `i=lf`, `w=` (empty).
    let missing_out = run_libra_command(
        &[
            "ls-files",
            "--format=i=[%(eolinfo:index)] w=[%(eolinfo:worktree)] a=[%(eolattr)] %(path)",
            "n_no_rule.txt",
        ],
        root,
    );
    assert_cli_success(&missing_out, "missing worktree eol format");
    assert_eq!(missing_out.stdout, b"i=[lf] w=[] a=[] n_no_rule.txt\n");

    // Directory replacing a tracked file -> `w=[]`, `i=[lf]`, `a=[text]`.
    fs::remove_file(root.join("c_text.txt")).unwrap();
    fs::create_dir(root.join("c_text.txt")).unwrap();
    let dir_out = run_libra_command(
        &[
            "ls-files",
            "--format=i=[%(eolinfo:index)] w=[%(eolinfo:worktree)] a=[%(eolattr)] %(path)",
            "c_text.txt",
        ],
        root,
    );
    assert_cli_success(&dir_out, "dir-replaced worktree eol format");
    assert_eq!(dir_out.stdout, b"i=[lf] w=[] a=[text] c_text.txt\n");
    fs::remove_dir(root.join("c_text.txt")).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        // Tracked symlink -> `i=[]`, `w=[]`, `a=[text eol=crlf]` (sub/*.txt).
        symlink("../a_text_lf.txt", root.join("sub/sym.txt")).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "sub/sym.txt"], root),
            "add tracked symlink",
        );
        let sym_out = run_libra_command(
            &[
                "ls-files",
                "--format=i=[%(eolinfo:index)] w=[%(eolinfo:worktree)] a=[%(eolattr)] %(path)",
                "sub/sym.txt",
            ],
            root,
        );
        assert_cli_success(&sym_out, "symlink eol format");
        assert_eq!(sym_out.stdout, b"i=[] w=[] a=[text eol=crlf] sub/sym.txt\n");

        // Regular tracked file swapped with a symlink in worktree -> must NOT follow symlink!
        fs::remove_file(root.join("d_auto.txt")).unwrap();
        symlink("a_text_lf.txt", root.join("d_auto.txt")).unwrap();
        let swapped_sym = run_libra_command(
            &[
                "ls-files",
                "--format=i=[%(eolinfo:index)] w=[%(eolinfo:worktree)] a=[%(eolattr)] %(path)",
                "d_auto.txt",
            ],
            root,
        );
        assert_cli_success(&swapped_sym, "worktree symlink swap eol format");
        assert_eq!(
            swapped_sym.stdout,
            b"i=[lf] w=[] a=[text=auto] d_auto.txt\n"
        );

        // FIFO replacing a tracked file -> must NOT hang, must return `w=[]`!
        let fifo_path = root.join("b_text_crlf.txt");
        fs::remove_file(&fifo_path).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .expect("mkfifo should execute");
        assert!(status.success(), "mkfifo failed");
        let fifo_out = run_libra_command(
            &[
                "ls-files",
                "--format=i=[%(eolinfo:index)] w=[%(eolinfo:worktree)] a=[%(eolattr)] %(path)",
                "b_text_crlf.txt",
            ],
            root,
        );
        assert_cli_success(&fifo_out, "fifo eol format must not hang");
        assert_eq!(
            fifo_out.stdout,
            b"i=[lf] w=[] a=[text eol=crlf] b_text_crlf.txt\n"
        );
        fs::remove_file(&fifo_path).unwrap();

        // Unreadable worktree file (`chmod 000`) -> `w=[]` (under non-root UID).
        // SAFETY: `geteuid` has no preconditions and returns the caller's effective UID.
        if unsafe { libc::geteuid() } != 0 {
            let unread = root.join("e_auto_lf.txt");
            fs::set_permissions(&unread, fs::Permissions::from_mode(0o000)).unwrap();
            let unread_out = run_libra_command(
                &[
                    "ls-files",
                    "--format=i=[%(eolinfo:index)] w=[%(eolinfo:worktree)] a=[%(eolattr)] %(path)",
                    "e_auto_lf.txt",
                ],
                root,
            );
            fs::set_permissions(&unread, fs::Permissions::from_mode(0o644)).unwrap();
            assert_cli_success(&unread_out, "unreadable worktree eol format");
            assert_eq!(
                unread_out.stdout,
                b"i=[lf] w=[] a=[text=auto eol=lf] e_auto_lf.txt\n"
            );
        }
    }
}

/// LF-06A read-only gate (issues/542.md): EOL format atoms and `--eol` never
/// mutate refs, index, objects, or working tree.
#[test]
fn lf06a_read_only() {
    let repo = setup_lf10_eol_attr_repo();
    let root = repo.path();

    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let before = snapshot_repo_persistent_state(root);

    assert_cli_success(
        &run_libra_command(&["ls-files", "--eol"], root),
        "ls-files --eol",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "ls-files",
                "--format=i/%(eolinfo:index) w/%(eolinfo:worktree) attr/%(eolattr) %(path)",
            ],
            root,
        ),
        "ls-files --format eol",
    );

    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let after = snapshot_repo_persistent_state(root);
    assert_eq!(
        refs_after, refs_before,
        "ls-files --format EOL atoms must not mutate refs"
    );
    assert_eq!(
        after, before,
        "ls-files --format EOL atoms must remain strictly read-only"
    );
}

#[cfg(unix)]
#[test]
fn lf10_eolattr_blocks_symlink_and_fifo_gitattributes() {
    use std::os::unix::fs::symlink;

    let scratch = tempdir().expect("create scratch dir");
    let outside = scratch.path().join("outside");
    let home = scratch.path().join("home");
    let root = scratch.path().join("repo");
    fs::create_dir_all(&outside).expect("create outside");
    fs::create_dir_all(&home).expect("create home");
    fs::create_dir_all(&root).expect("create repo");
    fs::write(outside.join("outside.attrs"), "*.txt text eol=crlf\n").expect("write outside.attrs");

    let run_in_repo = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
            .args(args)
            .current_dir(&root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("LIBRA_CONFIG_GLOBAL_DB", scratch.path().join("global.db"))
            .env("LIBRA_CONFIG_SYSTEM_DB", scratch.path().join("system.db"))
            .output()
            .expect("run libra")
    };

    assert_cli_success(&run_in_repo(&["init"]), "init");
    assert_cli_success(
        &run_in_repo(&["config", "user.name", "LF Tester"]),
        "user.name",
    );
    assert_cli_success(
        &run_in_repo(&["config", "user.email", "lf@example.com"]),
        "user.email",
    );
    fs::write(root.join("sample.txt"), "hello\n").expect("write sample.txt");
    assert_cli_success(&run_in_repo(&["add", "sample.txt"]), "add sample.txt");

    // 1. Symlinked .gitattributes pointing outside worktree must NOT be followed.
    symlink(outside.join("outside.attrs"), root.join(".gitattributes"))
        .expect("symlink .gitattributes");
    let sym_out = run_in_repo(&["ls-files", "--format=a=[%(eolattr)] %(path)", "sample.txt"]);
    assert_cli_success(&sym_out, "ls-files symlink .gitattributes");
    assert_eq!(
        sym_out.stdout, b"a=[] sample.txt\n",
        "symlinked .gitattributes outside worktree must be ignored"
    );
    fs::remove_file(root.join(".gitattributes")).expect("remove symlink .gitattributes");

    // 2. FIFO .gitattributes must NOT hang.
    let fifo_path = root.join(".gitattributes");
    let c_path =
        std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes()).expect("valid fifo path");
    // SAFETY: valid NUL-terminated path with mode 0600.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo .gitattributes should succeed");
    let fifo_out = run_in_repo(&["ls-files", "--format=a=[%(eolattr)] %(path)", "sample.txt"]);
    assert_cli_success(&fifo_out, "ls-files fifo .gitattributes must not hang");
    assert_eq!(
        fifo_out.stdout, b"a=[] sample.txt\n",
        "FIFO .gitattributes must be skipped without blocking"
    );
}

fn setup_lf08_icase_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create lf08 tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // Case-insensitive filesystems (NTFS by default on Windows) cannot hold
    // paths that differ only by case. Populate the index directly so the
    // fixture still exercises the exact 11 case-colliding tracked paths
    // without writing colliding files into the worktree.
    for rel in [
        "fOo/bar",
        "fOo/BAR2",
        "fOo/BaR/file.txt",
        "fOo/baz/y",
        "foo/bar",
        "foo/BAR2",
        "foo/BaR/file.txt",
        "foo/only_in_lower",
        "FOO/bar/x",
        "bar",
        "BAR",
    ] {
        let blob = run_libra_command_with_stdin(
            &["hash-object", "-w", "--stdin"],
            root,
            &format!("{rel}\n"),
        );
        assert_cli_success(&blob, &format!("hash-object {rel}"));
        let oid = String::from_utf8_lossy(&blob.stdout).trim().to_string();
        let cacheinfo = format!("100644,{oid},{rel}");
        let staged = run_libra_command(&["update-index", "--add", "--cacheinfo", &cacheinfo], root);
        assert_cli_success(&staged, &format!("update-index {rel}"));
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "lf08 fixture", "--no-verify"], root),
        "commit lf08 fixture",
    );

    // Keep the working directories non-colliding: fOo/BaR is the cwd for the
    // deep-path assertions, and UNTR is untracked. On case-sensitive
    // filesystems also create foo/UNTR so :(icase)untr must keep the literal
    // cwd prefix and report only the fOo/ directory.
    fs::create_dir_all(root.join("fOo/BaR")).expect("mkdir fOo/BaR");
    fs::create_dir_all(root.join("fOo/UNTR")).expect("mkdir fOo/UNTR");
    fs::write(root.join("fOo/UNTR/f1"), "u1\n").expect("write fOo/UNTR/f1");
    let case_probe = root.join(".lf08-case-probe");
    fs::create_dir(&case_probe).expect("create case probe dir");
    let case_insensitive = root.join(".LF08-CASE-PROBE").exists();
    fs::remove_dir(&case_probe).expect("remove case probe dir");
    if !case_insensitive {
        fs::create_dir_all(root.join("foo/UNTR")).expect("mkdir foo/UNTR");
        fs::write(root.join("foo/UNTR/f2"), "u2\n").expect("write foo/UNTR/f2");
    }

    repo
}

#[test]
fn lf08_icase_cwd() {
    let repo = setup_lf08_icase_repo();
    let sub = repo.path().join("fOo");
    let deep = repo.path().join("fOo/BaR");

    // TC-3400: subdirectory :(icase) keeps cwd prefix literal and folds only body.
    let out = run_libra_command(&["ls-files", ":(icase)bar"], &sub);
    assert_cli_success(&out, "ls-files :(icase)bar from fOo");
    assert_eq!(stdout_lines(&out), vec!["BaR/file.txt", "bar"]);

    // TC-3401: multi-pathspec :(icase)bar + ../bar.
    let out = run_libra_command(&["ls-files", ":(icase)bar", "../bar"], &sub);
    assert_cli_success(&out, "ls-files :(icase)bar ../bar from fOo");
    assert_eq!(stdout_lines(&out), vec!["../bar", "BaR/file.txt", "bar"]);

    // Parent traversal popping cwd folds repo-root body.
    let out = run_libra_command(&["ls-files", ":(icase)../bar"], &sub);
    assert_cli_success(&out, "ls-files :(icase)../bar from fOo");
    assert_eq!(stdout_lines(&out), vec!["../BAR", "../bar"]);

    // Partial parent traversal from fOo/BaR keeps literal fOo prefix.
    let out = run_libra_command(&["ls-files", ":(icase)../bar"], &deep);
    assert_cli_success(&out, "ls-files :(icase)../bar from fOo/BaR");
    assert_eq!(stdout_lines(&out), vec!["file.txt", "../bar"]);

    // Wildcard body + literal cwd prefix.
    let out = run_libra_command(&["ls-files", ":(icase)b*"], &sub);
    assert_cli_success(&out, "ls-files :(icase)b* from fOo");
    assert_eq!(
        stdout_lines(&out),
        vec!["BAR2", "BaR/file.txt", "bar", "baz/y"]
    );

    // :(top) and :(icase,top) match from repository root.
    let out = run_libra_command(&["ls-files", ":(top)bar"], &sub);
    assert_cli_success(&out, "ls-files :(top)bar from fOo");
    assert_eq!(stdout_lines(&out), vec!["../bar"]);

    let out = run_libra_command(&["ls-files", ":(icase,top)foo/bar"], &sub);
    assert_cli_success(&out, "ls-files :(icase,top)foo/bar from fOo");
    assert_eq!(
        stdout_lines(&out),
        vec![
            "../FOO/bar/x",
            "BaR/file.txt",
            "bar",
            "../foo/BaR/file.txt",
            "../foo/bar",
        ]
    );

    // --directory -o also respects literal cwd prefix.
    let out = run_libra_command(&["ls-files", "-o", "--directory", ":(icase)untr"], &sub);
    assert_cli_success(&out, "ls-files -o --directory :(icase)untr from fOo");
    assert_eq!(stdout_lines(&out), vec!["UNTR/"]);

    // --error-unmatch does not match sibling directory with different case.
    let out = run_libra_command(
        &["ls-files", "--error-unmatch", ":(icase)only_in_lower"],
        &sub,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "only_in_lower exists only under foo/, must fail --error-unmatch from fOo"
    );

    // Escaping the repository via ../ still fails closed.
    let out = run_libra_command(&["ls-files", ":(icase)../../outside"], &sub);
    assert!(
        !out.status.success(),
        "pathspec escaping repository must fail closed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("outside repository"),
        "expected OutsideRepository error, got: {stderr}"
    );
}

#[test]
fn lf08_read_only() {
    let repo = setup_lf08_icase_repo();
    let root = repo.path();
    let sub = root.join("fOo");

    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let before = snapshot_repo_persistent_state(root);
    assert_cli_success(
        &run_libra_command(&["ls-files", ":(icase)bar"], &sub),
        "ls-files :(icase)bar",
    );
    assert_cli_success(
        &run_libra_command(&["ls-files", "-o", "--directory", ":(icase)untr"], &sub),
        "ls-files -o --directory :(icase)untr",
    );
    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let after = snapshot_repo_persistent_state(root);
    assert_eq!(
        refs_after, refs_before,
        "ls-files :(icase) queries must not mutate refs"
    );
    assert_eq!(
        after, before,
        "ls-files :(icase) queries must remain strictly read-only"
    );
}

#[test]
fn plm05_ls_files_v_lowercase_assume_valid_tags() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::write(root.join("au.txt"), "one\n").expect("write au.txt");
    fs::write(root.join("both.txt"), "two\n").expect("write both.txt");
    fs::write(root.join("normal.txt"), "three\n").expect("write normal.txt");
    assert_cli_success(
        &run_libra_command(&["add", "au.txt", "both.txt", "normal.txt"], root),
        "add files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit files",
    );

    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "au.txt"], root),
        "mark au.txt assume-unchanged",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "both.txt"], root),
        "mark both.txt assume-unchanged",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "both.txt"], root),
        "mark both.txt skip-worktree",
    );

    // `-v` prints lowercase `h` and `s` for assume-unchanged entries; `-t` stays uppercase.
    let v_out = run_libra_command(
        &["ls-files", "-v", "au.txt", "both.txt", "normal.txt"],
        root,
    );
    assert_cli_success(&v_out, "ls-files -v");
    assert_eq!(
        stdout_lines(&v_out),
        vec!["h au.txt", "s both.txt", "H normal.txt"]
    );

    let t_out = run_libra_command(
        &["ls-files", "-t", "au.txt", "both.txt", "normal.txt"],
        root,
    );
    assert_cli_success(&t_out, "ls-files -t");
    assert_eq!(
        stdout_lines(&t_out),
        vec!["H au.txt", "S both.txt", "H normal.txt"]
    );

    // Modifying `au.txt` does NOT show up under `-m`.
    fs::write(root.join("au.txt"), "modified\n").expect("modify au.txt");
    let m_out = run_libra_command(&["ls-files", "-m", "au.txt"], root);
    assert_cli_success(&m_out, "ls-files -m on modified assume-unchanged");
    assert!(
        stdout_lines(&m_out).is_empty(),
        "ls-files -m must skip modified assume-unchanged entry"
    );

    // Deleting `au.txt` shows lowercase `r` under `-v -d`.
    fs::remove_file(root.join("au.txt")).expect("remove au.txt");
    let vd_out = run_libra_command(&["ls-files", "-v", "-d", "au.txt"], root);
    assert_cli_success(&vd_out, "ls-files -v -d on deleted assume-unchanged");
    assert_eq!(stdout_lines(&vd_out), vec!["r au.txt"]);
}

#[test]
fn plm06_recurse_submodules_incompatibility_diagnostics_and_traversal() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // AC1: `--recurse-submodules --error-unmatch` exits 128 with exact Git diagnostic.
    let err_unmatch = run_libra_command(
        &["ls-files", "--recurse-submodules", "--error-unmatch"],
        root,
    );
    assert_eq!(err_unmatch.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&err_unmatch.stderr);
    assert!(
        stderr.contains("--recurse-submodules does not support --error-unmatch"),
        "unexpected stderr: {stderr}"
    );

    // AC1 / TC-3394: `--recurse-submodules` with `--with-tree`, `--others`, `--deleted`,
    // `--modified`, `--unmerged`, or `--ignored` exits 128 with unsupported-mode diagnostic.
    for incompatible in [
        vec!["ls-files", "--recurse-submodules", "--with-tree=HEAD"],
        vec!["ls-files", "--recurse-submodules", "--others"],
        vec!["ls-files", "--recurse-submodules", "--deleted"],
        vec!["ls-files", "--recurse-submodules", "--modified"],
        vec!["ls-files", "--recurse-submodules", "--unmerged"],
        vec![
            "ls-files",
            "--recurse-submodules",
            "-i",
            "-c",
            "--exclude-standard",
        ],
    ] {
        let out = run_libra_command(&incompatible, root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{incompatible:?} must exit 128, got {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("unsupported mode"),
            "{incompatible:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Standalone `--recurse-submodules`: unpopulated gitlink emits gitlink path,
    // while populated `.libra` submodule recurses into `<sub/inner.txt>`.
    let unpop_oid = "1234567890abcdef1234567890abcdef12345678";
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{unpop_oid},unpop"),
            ],
            root,
        ),
        "stage unpopulated gitlink",
    );

    let sub_dir = root.join("submod");
    fs::create_dir_all(&sub_dir).unwrap();
    init_repo_via_cli(&sub_dir);
    configure_identity_via_cli(&sub_dir);
    fs::write(sub_dir.join("inner.txt"), "hello submodule\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "inner.txt"], &sub_dir),
        "add sub inner",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub init", "--no-verify"], &sub_dir),
        "commit sub",
    );
    let sub_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub_dir).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sub_head},submod"),
            ],
            root,
        ),
        "stage populated gitlink",
    );

    let rec = run_libra_command(&["ls-files", "--recurse-submodules"], root);
    assert_cli_success(&rec, "ls-files --recurse-submodules");
    let lines = stdout_lines(&rec);
    assert!(
        lines.contains(&"submod/inner.txt".to_string()),
        "got {lines:?}"
    );
    assert!(lines.contains(&"unpop".to_string()), "got {lines:?}");
    assert!(
        !lines.contains(&"submod".to_string()),
        "populated gitlink should expand: {lines:?}"
    );
}

#[test]
fn plm06_tc3345_deleted_wildcard_and_tc3405_error_unmatch_multi_pathspec() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // TC-3345 (t3010-ls-files-killed-modified.sh#7):
    // `ls-files --deleted -- "path?/file?"` returns `path2/file2` and `path3/file3`
    // even when parent directories `path2/` and `path3/` have been deleted.
    for (dir, file) in [
        ("path1", "file1"),
        ("path2", "file2"),
        ("path3", "file3"),
        ("path4", "other"),
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join(file), format!("{dir}/{file}\n")).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], root), "add path*");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "seed paths", "--no-verify"], root),
        "commit path*",
    );
    fs::remove_dir_all(root.join("path2")).unwrap();
    fs::remove_dir_all(root.join("path3")).unwrap();
    fs::remove_file(root.join("path4/other")).unwrap();

    let deleted = run_libra_command(&["ls-files", "--deleted", "--", "path?/file?"], root);
    assert_cli_success(&deleted, "TC-3345 ls-files --deleted -- path?/file?");
    assert_eq!(stdout_lines(&deleted), vec!["path2/file2", "path3/file3"]);

    // TC-3405 (t3020-ls-files-error-unmatch.sh#3):
    // `update-index --add foo bar` & commit -> `ls-files --error-unmatch foo bar` exits 0.
    fs::write(root.join("foo"), "foo\n").unwrap();
    fs::write(root.join("bar"), "bar\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["update-index", "--add", "foo", "bar"], root),
        "update-index --add foo bar",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add foo bar", "--no-verify"], root),
        "commit foo bar",
    );
    let eu = run_libra_command(&["ls-files", "--error-unmatch", "foo", "bar"], root);
    assert_cli_success(&eu, "TC-3405 ls-files --error-unmatch foo bar");
    assert_eq!(stdout_lines(&eu), vec!["bar", "foo"]);
    assert!(eu.stderr.is_empty(), "zero false-negative stderr expected");
}

#[test]
fn plm06_format_objectsize_padded_and_objecttype() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("ten.txt"), "0123456789\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "ten.txt"], root), "add ten.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ten", "--no-verify"], root),
        "commit ten",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,1234567890abcdef1234567890abcdef12345678,sub",
            ],
            root,
        ),
        "stage gitlink sub",
    );

    let out = run_libra_command(
        &[
            "ls-files",
            "--format=%(objecttype)|%(objectsize)|[%(objectsize:padded)]|%(path)",
        ],
        root,
    );
    assert_cli_success(&out, "ls-files --format objectsize/objecttype");
    assert_eq!(
        stdout_lines(&out),
        vec!["commit|-|[      -]|sub", "blob|11|[     11]|ten.txt"]
    );
}
