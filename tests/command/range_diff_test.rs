//! Tests for `libra range-diff`.

use std::{fs, path::Path};

use super::*;

fn commit_file(repo: &Path, path: &str, content: &str, message: &str) {
    fs::write(repo.join(path), content).expect("write worktree file");
    let add = run_libra_command(&["add", path], repo);
    assert_cli_success(&add, &format!("add {path}"));
    let commit = run_libra_command(&["commit", "-m", message, "--no-verify"], repo);
    assert_cli_success(&commit, &format!("commit {message}"));
}

fn setup_rebased_ranges_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    commit_file(p, "shared.txt", "line1\nline2\n", "base commit");

    // First series (`v1`): identical commit + modified commit + dropped commit.
    assert_cli_success(&run_libra_command(&["switch", "-c", "v1"], p), "create v1");
    commit_file(p, "same.txt", "unchanged patch\n", "feat: unchanged");
    commit_file(p, "edit.txt", "line1\nalpha\nbeta\ngamma\n", "feat: edit");
    commit_file(p, "dropped.txt", "only in v1\n", "feat: dropped");

    // Second series (`v2`): identical commit + modified commit + added commit.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(&run_libra_command(&["switch", "-c", "v2"], p), "create v2");
    commit_file(p, "same.txt", "unchanged patch\n", "feat: unchanged");
    commit_file(
        p,
        "edit.txt",
        "line1\nalpha\nBETA\ngamma\n",
        "feat: edit v2",
    );
    commit_file(p, "added.txt", "only in v2\n", "feat: added");

    repo
}

fn rev_parse(repo: &Path, revision: &str) -> String {
    let output = run_libra_command(&["rev-parse", revision], repo);
    assert_cli_success(&output, &format!("rev-parse {revision}"));
    String::from_utf8(output.stdout)
        .expect("rev-parse stdout is UTF-8")
        .trim()
        .to_string()
}

#[test]
fn range_diff_issue1276_abbrev_width_and_last_wins() {
    let repo = setup_rebased_ranges_repo();
    let p = repo.path();
    let left_same = rev_parse(p, "v1~2");
    let left_edit = rev_parse(p, "v1~1");
    let left_dropped = rev_parse(p, "v1");
    let right_same = rev_parse(p, "v2~2");
    let right_edit = rev_parse(p, "v2~1");
    let right_added = rev_parse(p, "v2");

    let default = run_libra_command(&["range-diff", "v1...v2"], p);
    assert_cli_success(&default, "range-diff default abbreviation");
    let bare = run_libra_command(&["range-diff", "--abbrev", "v1...v2"], p);
    assert_cli_success(&bare, "range-diff bare --abbrev");
    assert_eq!(bare.stdout, default.stdout);

    let assert_headers = |stdout: &[u8], width: usize| {
        let text = String::from_utf8_lossy(stdout);
        let headers: Vec<String> = text
            .lines()
            .filter(|line| !line.starts_with(' '))
            .map(ToString::to_string)
            .collect();
        let missing = "-".repeat(width);
        let expected = vec![
            format!(
                "1:  {} = 1:  {} feat: unchanged",
                &left_same[..width],
                &right_same[..width]
            ),
            format!(
                "2:  {} ! 2:  {} feat: edit v2",
                &left_edit[..width],
                &right_edit[..width]
            ),
            format!(
                "3:  {} < -:  {missing} feat: dropped",
                &left_dropped[..width]
            ),
            format!("-:  {missing} > 3:  {} feat: added", &right_added[..width]),
        ];
        assert_eq!(headers, expected);
    };

    assert_headers(&default.stdout, 7);
    for option in ["--abbrev=1", "--abbrev=3", "--abbrev=4"] {
        let output = run_libra_command(&["range-diff", option, "v1...v2"], p);
        assert_cli_success(&output, &format!("range-diff {option}"));
        assert_headers(&output.stdout, 4);
    }
    for (options, width) in [
        (vec!["--abbrev=10"], 10),
        (vec!["--abbrev=0"], 40),
        (vec!["--abbrev=40"], 40),
        (vec!["--abbrev=41"], 40),
        (vec!["--abbrev=100"], 40),
        (vec!["--no-abbrev"], 40),
        (vec!["--no-abbrev", "--abbrev=10"], 10),
        (vec!["--abbrev=10", "--no-abbrev"], 40),
    ] {
        let mut args = vec!["range-diff"];
        args.extend(options);
        args.push("v1...v2");
        let output = run_libra_command(&args, p);
        assert_cli_success(&output, &format!("range-diff {args:?}"));
        assert_headers(&output.stdout, width);
    }
}

#[test]
fn range_diff_issue1276_abbrev_invalid_values() {
    let repo = setup_rebased_ranges_repo();
    for value in ["", "abc"] {
        let option = format!("--abbrev={value}");
        let output = run_libra_command(&["range-diff", &option, "v1...v2"], repo.path());
        assert_eq!(output.status.code(), Some(129), "range-diff {option}");
        assert!(output.stdout.is_empty(), "range-diff {option} stdout");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("option `abbrev' expects a numerical value"),
            "range-diff {option} stderr: {stderr}"
        );
    }
}

#[test]
fn range_diff_issue1276_stat_exact_output() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\n";
    commit_file(p, "file.txt", base, "base");

    assert_cli_success(&run_libra_command(&["switch", "-c", "v1"], p), "create v1");
    commit_file(
        p,
        "file.txt",
        &base.replace("line 6", "old change"),
        "shared subject for a sufficiently similar patch",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    assert_cli_success(&run_libra_command(&["switch", "-c", "v2"], p), "create v2");
    commit_file(
        p,
        "file.txt",
        &base.replace("line 6", "new change"),
        "shared subject for a sufficiently similar patch",
    );

    let left = rev_parse(p, "v1");
    let right = rev_parse(p, "v2");
    let output = run_libra_command(&["range-diff", "--stat", "main..v1", "main..v2"], p);
    assert_cli_success(&output, "range-diff --stat");
    let header = format!(
        "1:  {} ! 1:  {} shared subject for a sufficiently similar patch\n",
        &left[..7],
        &right[..7]
    );
    let expected = format!(
        "{header}     a => b | 2 +-\n     1 file changed, 1 insertion(+), 1 deletion(-)\n"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);

    let suppressed = run_libra_command(
        &[
            "range-diff",
            "--stat",
            "--no-patch",
            "main..v1",
            "main..v2",
        ],
        p,
    );
    assert_cli_success(&suppressed, "range-diff --stat --no-patch");
    assert_eq!(String::from_utf8_lossy(&suppressed.stdout), header);

    let restored = run_libra_command(
        &[
            "range-diff",
            "--no-patch",
            "--stat",
            "main..v1",
            "main..v2",
        ],
        p,
    );
    assert_cli_success(&restored, "range-diff --no-patch --stat");
    assert_eq!(String::from_utf8_lossy(&restored.stdout), expected);
}

#[test]
fn range_diff_issue1276_existing_option_controls() {
    let repo = setup_rebased_ranges_repo();
    let p = repo.path();
    for options in [
        vec!["--no-color"],
        vec!["--creation-factor=60"],
        vec!["--notes=review"],
        vec!["--notes=review", "--no-notes"],
    ] {
        let mut args = vec!["range-diff"];
        args.extend(options);
        args.push("v1...v2");
        let output = run_libra_command(&args, p);
        assert_cli_success(&output, &format!("range-diff control {args:?}"));
    }

    for option in ["--range-diff-notes=review", "--stat=80,40"] {
        let output = run_libra_command(&["range-diff", option, "v1...v2"], p);
        assert_eq!(output.status.code(), Some(129), "range-diff {option}");
        assert!(output.stdout.is_empty(), "range-diff {option} stdout");
    }

    let singular = run_libra_command(&["diff", "--no-rename", "HEAD"], p);
    assert_eq!(singular.status.code(), Some(129));
    assert!(singular.stdout.is_empty());
    assert_cli_success(
        &run_libra_command(&["diff", "--no-renames", "HEAD"], p),
        "diff --no-renames control",
    );
}

#[test]
fn range_diff_supports_one_two_and_three_arg_invocation_forms() {
    let repo = setup_rebased_ranges_repo();
    let p = repo.path();

    let sym = run_libra_command(&["range-diff", "v1...v2"], p);
    assert_cli_success(&sym, "range-diff v1...v2");
    let two = run_libra_command(&["range-diff", "main..v1", "main..v2"], p);
    assert_cli_success(&two, "range-diff main..v1 main..v2");
    let three = run_libra_command(&["range-diff", "main", "v1", "v2"], p);
    assert_cli_success(&three, "range-diff main v1 v2");

    let sym_txt = String::from_utf8_lossy(&sym.stdout);
    let two_txt = String::from_utf8_lossy(&two.stdout);
    let three_txt = String::from_utf8_lossy(&three.stdout);
    assert_eq!(sym_txt, two_txt);
    assert_eq!(sym_txt, three_txt);

    assert!(
        sym_txt.contains(" = "),
        "expected unchanged match '=': {sym_txt}"
    );
    assert!(sym_txt.contains("feat: unchanged"), "{sym_txt}");
    assert!(
        sym_txt.contains(" ! "),
        "expected modified match '!': {sym_txt}"
    );
    assert!(
        sym_txt.contains("@@ Metadata"),
        "expected Metadata hunk header: {sym_txt}"
    );
    assert!(
        sym_txt.contains("-+beta"),
        "expected inner diff '-+beta': {sym_txt}"
    );
    assert!(
        sym_txt.contains("++BETA"),
        "expected inner diff '++BETA': {sym_txt}"
    );
    assert!(
        sym_txt.contains(" < "),
        "expected deleted '<' commit: {sym_txt}"
    );
    assert!(sym_txt.contains("feat: dropped"), "{sym_txt}");
    assert!(
        sym_txt.contains(" > "),
        "expected added '>' commit: {sym_txt}"
    );
    assert!(sym_txt.contains("feat: added"), "{sym_txt}");
}

#[test]
fn range_diff_left_only_right_only_and_creation_factor() {
    let repo = setup_rebased_ranges_repo();
    let p = repo.path();

    let left_only = run_libra_command(&["range-diff", "--left-only", "v1...v2"], p);
    assert_cli_success(&left_only, "range-diff --left-only");
    let left_txt = String::from_utf8_lossy(&left_only.stdout);
    assert!(left_txt.contains("feat: dropped"), "{left_txt}");
    assert!(
        !left_txt.contains("feat: added"),
        "--left-only must hide '>': {left_txt}"
    );

    let right_only = run_libra_command(&["range-diff", "--right-only", "v1...v2"], p);
    assert_cli_success(&right_only, "range-diff --right-only");
    let right_txt = String::from_utf8_lossy(&right_only.stdout);
    assert!(right_txt.contains("feat: added"), "{right_txt}");
    assert!(
        !right_txt.contains("feat: dropped"),
        "--right-only must hide '<': {right_txt}"
    );

    // creation-factor=0 breaks fuzzy matches (while preserving exact matches '=').
    let zero_cf = run_libra_command(&["range-diff", "--creation-factor=0", "v1...v2"], p);
    assert_cli_success(&zero_cf, "range-diff --creation-factor=0");
    let zero_txt = String::from_utf8_lossy(&zero_cf.stdout);
    assert!(
        zero_txt.contains(" = "),
        "exact match must survive cf=0: {zero_txt}"
    );
    assert!(
        !zero_txt.contains(" ! "),
        "fuzzy match must be rejected at cf=0: {zero_txt}"
    );
}

#[test]
fn range_diff_notes_no_patch_and_dual_vs_single_color() {
    let repo = setup_rebased_ranges_repo();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "reviewed-ok", "v2~1"], p),
        "add commit note",
    );

    let with_notes = run_libra_command(&["range-diff", "--notes", "v1...v2"], p);
    assert_cli_success(&with_notes, "range-diff --notes");
    let notes_txt = String::from_utf8_lossy(&with_notes.stdout);
    assert!(notes_txt.contains(" ## Notes ##"), "{notes_txt}");
    assert!(notes_txt.contains("reviewed-ok"), "{notes_txt}");

    let no_notes = run_libra_command(&["range-diff", "--notes", "--no-notes", "v1...v2"], p);
    assert_cli_success(&no_notes, "range-diff --no-notes");
    assert!(!String::from_utf8_lossy(&no_notes.stdout).contains("reviewed-ok"));

    let no_patch = run_libra_command(&["range-diff", "-s", "v1...v2"], p);
    assert_cli_success(&no_patch, "range-diff -s");
    let no_patch_txt = String::from_utf8_lossy(&no_patch.stdout);
    assert!(no_patch_txt.contains(" ! "), "{no_patch_txt}");
    assert!(
        !no_patch_txt.contains("@@ "),
        "-s must suppress diff hunks: {no_patch_txt}"
    );

    let dual = run_libra_command(&["--color=always", "range-diff", "v1...v2"], p);
    assert_cli_success(&dual, "range-diff --color=always");
    let dual_txt = String::from_utf8_lossy(&dual.stdout);
    assert!(
        dual_txt.contains("\x1b[7m\x1b[31m-\x1b[m"),
        "expected dual-color reverse '-': {dual_txt}"
    );
    assert!(
        dual_txt.contains("\x1b[7m\x1b[32m+\x1b[m"),
        "expected dual-color reverse '+': {dual_txt}"
    );

    let simple = run_libra_command(
        &["--color=always", "range-diff", "--no-dual-color", "v1...v2"],
        p,
    );
    assert_cli_success(&simple, "range-diff --no-dual-color");
    let simple_txt = String::from_utf8_lossy(&simple.stdout);
    assert!(
        !simple_txt.contains("\x1b[7m"),
        "--no-dual-color must omit reverse highlight: {simple_txt}"
    );
    assert!(simple_txt.contains("\x1b[31m-"), "{simple_txt}");
}

#[test]
fn range_diff_diff_merges_and_json() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "create side",
    );
    commit_file(p, "side.txt", "side\n", "side work");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    commit_file(p, "main.txt", "main\n", "main work");

    assert_cli_success(&run_libra_command(&["switch", "-c", "m1"], p), "create m1");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "side", "-m", "merge v1"], p),
        "merge side into m1",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main 2");
    assert_cli_success(&run_libra_command(&["switch", "-c", "m2"], p), "create m2");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "side", "-m", "merge v2"], p),
        "merge side into m2",
    );

    // Default skips merge commits (`merge v1` / `merge v2`), keeping only shared `side work`.
    let default_out = run_libra_command(&["range-diff", "main..m1", "main..m2"], p);
    assert_cli_success(&default_out, "range-diff default ignores merge");
    let default_txt = String::from_utf8_lossy(&default_out.stdout);
    assert!(!default_txt.contains("merge v1"), "{default_txt}");
    assert!(!default_txt.contains("merge v2"), "{default_txt}");
    assert!(default_txt.contains("side work"), "{default_txt}");

    // `--diff-merges=first-parent` compares the merges.
    let fp = run_libra_command(
        &[
            "range-diff",
            "--diff-merges=first-parent",
            "main..m1",
            "main..m2",
        ],
        p,
    );
    assert_cli_success(&fp, "range-diff --diff-merges=first-parent");
    let fp_txt = String::from_utf8_lossy(&fp.stdout);
    assert!(fp_txt.contains("merge v"), "{fp_txt}");

    // `--remerge-diff` also handles the merge commits cleanly.
    let rm = run_libra_command(&["range-diff", "--remerge-diff", "main..m1", "main..m2"], p);
    assert_cli_success(&rm, "range-diff --remerge-diff");
    assert!(String::from_utf8_lossy(&rm.stdout).contains("merge v2"));

    // `--json` emits structured entry data.
    let json_out = run_libra_command(
        &[
            "--json",
            "range-diff",
            "--diff-merges=first-parent",
            "main..m1",
            "main..m2",
        ],
        p,
    );
    assert_cli_success(&json_out, "range-diff --json");
    let json = parse_json_stdout(&json_out);
    assert_eq!(json["data"]["creation_factor"], 60);
    assert!(
        json["data"]["entries"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
}

#[test]
fn range_diff_remerge_diff_writes_zero_objects_and_works_read_only() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    commit_file(p, "conflict.txt", "line1\nbase\nline3\n", "base conflict");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], p),
        "create side",
    );
    commit_file(p, "conflict.txt", "line1\nside\nline3\n", "side edit");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main");
    commit_file(p, "conflict.txt", "line1\nours\nline3\n", "main edit");

    // Two conflicting merges of `main` + `side` resolved differently; remerging their
    // parents synthesizes conflict-marker blobs & merged parent trees in memory.
    assert_cli_success(&run_libra_command(&["switch", "-c", "m1"], p), "create m1");
    let _ = run_libra_command(&["merge", "side"], p);
    fs::write(p.join("conflict.txt"), "line1\nresolved-v1\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add m1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "merge v1", "--no-verify"], p),
        "commit m1",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "back to main 2");
    assert_cli_success(&run_libra_command(&["switch", "-c", "m2"], p), "create m2");
    let _ = run_libra_command(&["merge", "side"], p);
    fs::write(p.join("conflict.txt"), "line1\nresolved-v2\nline3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add m2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "merge v2", "--no-verify"], p),
        "commit m2",
    );

    let objects_before = count_objects_snapshot(p);

    #[cfg(unix)]
    struct ReadOnlyObjectsGuard {
        root: std::path::PathBuf,
    }
    #[cfg(unix)]
    impl ReadOnlyObjectsGuard {
        fn set_readonly_recursive(dir: &Path, readonly: bool) {
            use std::os::unix::fs::PermissionsExt;
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if readonly {
                        Self::set_readonly_recursive(&path, true);
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o555));
                    } else {
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o755));
                        Self::set_readonly_recursive(&path, false);
                    }
                } else {
                    let mode = if readonly { 0o444 } else { 0o644 };
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
                }
            }
        }
        fn lock(root: std::path::PathBuf) -> Self {
            use std::os::unix::fs::PermissionsExt;
            Self::set_readonly_recursive(&root, true);
            let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o555));
            Self { root }
        }
    }
    #[cfg(unix)]
    impl Drop for ReadOnlyObjectsGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.root, fs::Permissions::from_mode(0o755));
            Self::set_readonly_recursive(&self.root, false);
        }
    }

    #[cfg(unix)]
    let _ro_guard = ReadOnlyObjectsGuard::lock(p.join(".libra/objects"));

    let remerge = run_libra_command(&["range-diff", "--remerge-diff", "main..m1", "main..m2"], p);
    assert_cli_success(
        &remerge,
        "range-diff --remerge-diff against read-only object store",
    );
    let txt = String::from_utf8_lossy(&remerge.stdout);
    assert!(txt.contains("resolved-v1"), "{txt}");
    assert!(txt.contains("resolved-v2"), "{txt}");
    assert_no_objects_written(
        p,
        &objects_before,
        "range-diff --remerge-diff must write zero objects",
    );
}
