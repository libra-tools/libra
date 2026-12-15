//! Integration tests for `libra merge-file`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, path::Path, process::Output};

use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, create_committed_repo_via_cli, parse_cli_error_stderr, parse_json_stdout,
    run_libra_command, run_libra_command_with_stdin,
};

fn stdout_str(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// Write the three input files into `dir` and return their fixed names.
fn write_inputs(dir: &Path, ours: &str, base: &str, theirs: &str) {
    fs::write(dir.join("ours.txt"), ours).unwrap();
    fs::write(dir.join("base.txt"), base).unwrap();
    fs::write(dir.join("theirs.txt"), theirs).unwrap();
}

fn merge_file(dir: &Path, args: &[&str]) -> Output {
    let mut full = vec!["merge-file"];
    full.extend_from_slice(args);
    full.extend_from_slice(&["ours.txt", "base.txt", "theirs.txt"]);
    run_libra_command(&full, dir)
}

#[test]
fn merge_file_driver_uses_attributes_in_repo_and_text_outside() {
    let repo = init_repo();
    write_inputs(
        repo.path(),
        "top\nours\nbottom\n",
        "top\nbase\nbottom\n",
        "top\ntheirs\nbottom\n",
    );
    fs::write(repo.path().join(".gitattributes"), "*.txt merge=union\n").unwrap();
    let union = merge_file(repo.path(), &["-p"]);
    assert_eq!(
        union.status.code(),
        Some(0),
        "repository union driver should merge cleanly: {}",
        String::from_utf8_lossy(&union.stderr)
    );
    assert_eq!(stdout_str(&union), "top\nours\ntheirs\nbottom\n");

    let default_repo = init_repo();
    write_inputs(
        default_repo.path(),
        "top\nours\nbottom\n",
        "top\nbase\nbottom\n",
        "top\ntheirs\nbottom\n",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.default", "union"], default_repo.path()),
        "configure merge-file default driver",
    );
    let default_union = merge_file(default_repo.path(), &["-p"]);
    assert_eq!(
        default_union.status.code(),
        Some(0),
        "repository default union driver should merge cleanly: {}",
        String::from_utf8_lossy(&default_union.stderr)
    );
    assert_eq!(stdout_str(&default_union), "top\nours\ntheirs\nbottom\n");

    let outside = tempdir().unwrap();
    write_inputs(
        outside.path(),
        "top\nours\nbottom\n",
        "top\nbase\nbottom\n",
        "top\ntheirs\nbottom\n",
    );
    fs::write(outside.path().join(".gitattributes"), "*.txt merge=union\n").unwrap();
    let text = merge_file(outside.path(), &["-p"]);
    assert_eq!(
        text.status.code(),
        Some(1),
        "outside-repo merge-file stays text"
    );
    assert!(stdout_str(&text).contains("<<<<<<< ours"));
}

#[test]
fn merge_file_driver_binary_keeps_current_without_markers() {
    let repo = init_repo();
    write_inputs(
        repo.path(),
        "top\nours\nbottom\n",
        "top\nbase\nbottom\n",
        "top\ntheirs\nbottom\n",
    );
    fs::write(repo.path().join(".gitattributes"), "*.txt -merge\n").unwrap();
    let output = merge_file(repo.path(), &["-p"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(stdout_str(&output), "top\nours\nbottom\n");
}

#[test]
fn clean_merge_combines_non_overlapping_changes() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "X\nb\nc\n", "a\nb\nc\n", "a\nb\nZ\n");
    let out = merge_file(dir.path(), &["-p"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "clean merge should exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_str(&out), "X\nb\nZ\n");
}

#[test]
fn conflict_emits_markers_and_exits_1() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "a\nOURS\nc\n", "a\nb\nc\n", "a\nTHEIRS\nc\n");
    let out = merge_file(dir.path(), &["-p"]);
    assert_eq!(out.status.code(), Some(1), "conflict should exit 1");
    let merged = stdout_str(&out);
    assert!(
        merged.contains("<<<<<<< ours"),
        "missing ours marker: {merged}"
    );
    assert!(merged.contains("======="), "missing separator: {merged}");
    assert!(
        merged.contains(">>>>>>> theirs"),
        "missing theirs marker: {merged}"
    );
    assert!(
        !merged.contains("||||||| original"),
        "the default style must remain distinct from --diff3: {merged}"
    );
}

#[test]
fn diff3_includes_base_section() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "a\nOURS\nc\n", "a\nBASE\nc\n", "a\nTHEIRS\nc\n");
    let out = merge_file(dir.path(), &["-p", "--diff3"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stdout_str(&out).contains("|||||||"),
        "diff3 should include the base marker: {}",
        stdout_str(&out)
    );
}

#[test]
fn stdout_mode_does_not_modify_current() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "X\nb\nc\n", "a\nb\nc\n", "a\nb\nZ\n");
    merge_file(dir.path(), &["-p"]);
    assert_eq!(
        fs::read_to_string(dir.path().join("ours.txt")).unwrap(),
        "X\nb\nc\n",
        "-p must not modify the current file"
    );
}

#[test]
fn write_mode_overwrites_current() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "X\nb\nc\n", "a\nb\nc\n", "a\nb\nZ\n");
    let out = merge_file(dir.path(), &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(dir.path().join("ours.txt")).unwrap(),
        "X\nb\nZ\n",
        "write mode should overwrite the current file with the merge"
    );
}

fn init_repo() -> TempDir {
    let repo = tempdir().unwrap();
    assert!(run_libra_command(&["init"], repo.path()).status.success());
    repo
}

#[test]
fn write_mode_clean_leaves_no_backup() {
    let repo = init_repo();
    write_inputs(repo.path(), "X\nb\nc\n", "a\nb\nc\n", "a\nb\nZ\n");
    let out = merge_file(repo.path(), &[]);
    assert_eq!(out.status.code(), Some(0));
    let backup_dir = repo.path().join(".libra/merge-file-backup");
    let empty = !backup_dir.exists()
        || fs::read_dir(&backup_dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true);
    assert!(empty, "a clean merge should leave no backup");
}

#[test]
fn write_mode_conflict_keeps_backup() {
    let repo = init_repo();
    let original = "a\nOURS\nc\n";
    write_inputs(repo.path(), original, "a\nb\nc\n", "a\nTHEIRS\nc\n");
    let out = merge_file(repo.path(), &[]);
    assert_eq!(out.status.code(), Some(1));
    let backup = repo.path().join(".libra/merge-file-backup/ours.txt");
    assert!(backup.exists(), "conflict should keep the backup");
    assert_eq!(
        fs::read_to_string(&backup).unwrap(),
        original,
        "backup should hold the original current content"
    );
}

#[test]
fn binary_input_is_rejected() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("ours.txt"), b"a\0b").unwrap();
    fs::write(dir.path().join("base.txt"), "a\nb\n").unwrap();
    fs::write(dir.path().join("theirs.txt"), "a\nc\n").unwrap();
    let out = merge_file(dir.path(), &["-p"]);
    assert_eq!(
        out.status.code(),
        Some(128),
        "binary input must be rejected"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot merge binary files"),
        "stderr should explain the binary rejection: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn empty_inputs_are_allowed() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "", "", "");
    let out = merge_file(dir.path(), &["-p"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_str(&out), "");
}

#[test]
fn missing_input_file_is_an_error() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("base.txt"), "a\n").unwrap();
    fs::write(dir.path().join("theirs.txt"), "b\n").unwrap();
    // ours.txt does not exist.
    let out = run_libra_command(
        &["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"],
        dir.path(),
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn json_reports_conflict_and_written() {
    let dir = tempdir().unwrap();
    write_inputs(dir.path(), "a\nOURS\nc\n", "a\nb\nc\n", "a\nTHEIRS\nc\n");
    let out = run_libra_command(
        &[
            "--json",
            "merge-file",
            "-p",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        dir.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "conflict exits 1 even with --json"
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["conflict"].as_bool(), Some(true));
    assert_eq!(json["data"]["written"].as_bool(), Some(false));
}

/// W2 §C.4.3: the in-place backup lives in the ACTING worktree's local
/// gitdir — a linked worktree's conflicted merge backs up under its own
/// `.libra/merge-file-backup/`, and same-named files in two worktrees never
/// share (or clean up) each other's backups.
#[test]
fn backup_is_worktree_local() {
    let repo = create_committed_repo_via_cli();
    let main = repo.path();
    let wt_root = tempfile::tempdir().expect("wt root");
    let wt = wt_root.path().join("mf-wt");
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "mf-wt", "--path", wt.to_str().unwrap()],
            main,
        ),
        "worktree add",
    );

    // Identical conflicting three-way inputs in BOTH worktrees.
    for dir in [main, wt.as_path()] {
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        std::fs::write(dir.join("ours.txt"), "ours\n").unwrap();
        std::fs::write(dir.join("theirs.txt"), "theirs\n").unwrap();
    }
    let wt_merge = run_libra_command(&["merge-file", "ours.txt", "base.txt", "theirs.txt"], &wt);
    assert_eq!(wt_merge.status.code(), Some(1), "conflict exits 1");
    assert!(
        wt.join(".libra/merge-file-backup/ours.txt").exists(),
        "the linked worktree's backup lives in ITS local gitdir"
    );
    assert!(
        !main.join(".libra/merge-file-backup/ours.txt").exists(),
        "nothing leaked into the shared/common storage"
    );

    // Main's own conflicted merge lands in main's gitdir; both coexist.
    let main_merge = run_libra_command(&["merge-file", "ours.txt", "base.txt", "theirs.txt"], main);
    assert_eq!(main_merge.status.code(), Some(1), "conflict exits 1");
    assert!(main.join(".libra/merge-file-backup/ours.txt").exists());
    assert!(
        wt.join(".libra/merge-file-backup/ours.txt").exists(),
        "main's merge did not clean up the linked worktree's backup"
    );

    // A CLEAN merge in main removes MAIN's own backup (the cleanup branch)
    // while the linked worktree's backup for the same filename survives.
    std::fs::write(main.join("base.txt"), "b\n").unwrap();
    std::fs::write(main.join("ours.txt"), "x\n").unwrap();
    std::fs::write(main.join("theirs.txt"), "b\n").unwrap();
    let clean_merge =
        run_libra_command(&["merge-file", "ours.txt", "base.txt", "theirs.txt"], main);
    assert_eq!(clean_merge.status.code(), Some(0), "clean merge exits 0");
    assert!(
        !main.join(".libra/merge-file-backup/ours.txt").exists(),
        "main's clean merge removed its OWN backup"
    );
    assert!(
        wt.join(".libra/merge-file-backup/ours.txt").exists(),
        "the linked worktree's same-named backup survives main's cleanup"
    );
}

/// MX-13 (issues/481, ADR-MX-13): `-L` labels, `--ours`/`--theirs`, `--union`,
/// `--marker-size`, and Git's default label rule (file names, not
/// ours/original/theirs).
#[test]
fn merge_file_labels_and_conflict_preferences() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::write(root.join("base.txt"), "a\nb\nc\n").unwrap();
    fs::write(root.join("ours.txt"), "a\nOURS\nc\n").unwrap();
    fs::write(root.join("theirs.txt"), "a\nTHEIRS\nc\n").unwrap();

    let reset_ours = || fs::write(root.join("ours.txt"), "a\nOURS\nc\n").unwrap();

    // Default labels are the FILE NAMES (Git's rule), not ours/original/theirs.
    let out = run_libra_command(
        &["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"],
        root,
    );
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("<<<<<<< ours.txt") && text.contains(">>>>>>> theirs.txt"),
        "default labels must be the file names: {text}"
    );

    // `-L` overrides each label in order.
    reset_ours();
    let out = run_libra_command(
        &[
            "merge-file",
            "-p",
            "-L",
            "mine",
            "-L",
            "ancestor",
            "-L",
            "yours",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
    );
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("<<<<<<< mine") && text.contains(">>>>>>> yours"),
        "-L labels must replace the defaults: {text}"
    );

    // `--ours` keeps our side, `--theirs` keeps theirs, both clean.
    reset_ours();
    let out = run_libra_command(
        &[
            "merge-file",
            "-p",
            "--ours",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
    );
    assert!(out.status.success(), "--ours must be clean");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("OURS") && !text.contains("THEIRS"),
        "--ours: {text}"
    );

    reset_ours();
    let out = run_libra_command(
        &[
            "merge-file",
            "-p",
            "--theirs",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
    );
    assert!(out.status.success(), "--theirs must be clean");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("THEIRS") && !text.contains("OURS"),
        "--theirs: {text}"
    );

    // `--union` concatenates both sides and never reports a conflict.
    reset_ours();
    let out = run_libra_command(
        &[
            "merge-file",
            "-p",
            "--union",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
    );
    assert_eq!(out.status.code(), Some(0), "--union must exit 0");
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("OURS") && text.contains("THEIRS") && !text.contains("<<<<<<<"),
        "--union concatenates both sides: {text}"
    );

    // `--marker-size` widens the marker lines.
    reset_ours();
    let out = run_libra_command(
        &[
            "merge-file",
            "-p",
            "--marker-size=10",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
    );
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("<<<<<<<<<< ") && text.contains("=========="),
        "--marker-size=10 must widen the markers: {text}"
    );
}

#[test]
fn merge_file_conflict_is_silent_on_stderr() {
    let outside = tempdir().unwrap();
    write_inputs(
        outside.path(),
        "top\nours\nbottom\n",
        "top\nbase\nbottom\n",
        "top\ntheirs\nbottom\n",
    );

    let stdout_mode = merge_file(outside.path(), &["-p"]);
    assert_eq!(stdout_mode.status.code(), Some(1));
    assert!(stdout_str(&stdout_mode).contains("<<<<<<< ours"));
    assert_eq!(
        String::from_utf8_lossy(&stdout_mode.stderr),
        "",
        "Git does not warn on --stdout conflicts"
    );

    let in_place = merge_file(outside.path(), &[]);
    assert_eq!(in_place.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&in_place.stderr),
        "",
        "Git does not warn on in-place conflicts"
    );
    assert!(
        fs::read_to_string(outside.path().join("ours.txt"))
            .unwrap()
            .contains("<<<<<<< ours")
    );
}

// ===========================================================================
// Issue #554 M554-01: `merge.conflictStyle` configuration cascade
// ===========================================================================

#[test]
fn issue_554_config_style() {
    use super::run_libra_command_with_env;

    let env_dir = tempfile::tempdir().expect("isolated config env");
    let home = env_dir.path().join("home");
    let xdg = env_dir.path().join("xdg");
    let global_dir = env_dir.path().join("global");
    let system_dir = env_dir.path().join("system");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    fs::create_dir_all(&system_dir).unwrap();
    let global_db = global_dir.join("config.db");
    let system_db = system_dir.join("config.db");
    let home_s = home.to_string_lossy().into_owned();
    let xdg_s = xdg.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let iso_env: [(&str, &str); 4] = [
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &xdg_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
    ];

    let repo = tempfile::tempdir().expect("repo");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], root, &iso_env),
        "init repo",
    );
    write_inputs(
        root,
        "top\nOURS\nbottom\n",
        "top\nBASE\nbottom\n",
        "top\nTHEIRS\nbottom\n",
    );

    // Baseline explicit `--diff3` and default `merge` outputs.
    let explicit_diff3 = run_libra_command_with_env(
        &[
            "merge-file",
            "--diff3",
            "-p",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(explicit_diff3.status.code(), Some(1));
    assert!(stdout_str(&explicit_diff3).contains("||||||| base.txt"));

    // AC4: no config -> default `merge` style (no `|||||||` section).
    let no_cfg = run_libra_command_with_env(
        &["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"],
        root,
        &iso_env,
    );
    assert_eq!(no_cfg.status.code(), Some(1));
    assert!(!stdout_str(&no_cfg).contains("|||||||"));

    // AC1: local `merge.conflictStyle=diff3` overrides global `merge`.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--global", "merge.conflictStyle", "merge"],
            root,
            &iso_env,
        ),
        "set global merge",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--local", "merge.conflictStyle", "diff3"],
            root,
            &iso_env,
        ),
        "set local diff3",
    );
    let local_diff3 = run_libra_command_with_env(
        &["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"],
        root,
        &iso_env,
    );
    assert_eq!(local_diff3.status.code(), Some(1));
    assert_eq!(
        local_diff3.stdout, explicit_diff3.stdout,
        "AC1: local diff3 must match explicit --diff3"
    );

    // AC5: custom `--marker-size` config-driven diff3 matches explicit `--diff3 --marker-size=10`.
    let explicit_ms = run_libra_command_with_env(
        &[
            "merge-file",
            "--diff3",
            "--marker-size=10",
            "-p",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(explicit_ms.status.code(), Some(1));
    let config_ms = run_libra_command_with_env(
        &[
            "merge-file",
            "--marker-size=10",
            "-p",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(config_ms.status.code(), Some(1));
    assert_eq!(
        config_ms.stdout, explicit_ms.stdout,
        "AC5: config diff3 with --marker-size must match explicit --diff3"
    );

    // AC3: explicit `--diff3` overrides valid local `merge` style.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--local", "merge.conflictStyle", "merge"],
            root,
            &iso_env,
        ),
        "set local merge",
    );
    let override_diff3 = run_libra_command_with_env(
        &[
            "merge-file",
            "--diff3",
            "-p",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(override_diff3.status.code(), Some(1));
    assert_eq!(override_diff3.stdout, explicit_diff3.stdout);

    // AC2: outside-repo isolated global `merge.conflictStyle=diff3` takes effect.
    let outside = tempfile::tempdir().expect("outside dir");
    write_inputs(
        outside.path(),
        "top\nOURS\nbottom\n",
        "top\nBASE\nbottom\n",
        "top\nTHEIRS\nbottom\n",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--global", "merge.conflictStyle", "diff3"],
            outside.path(),
            &iso_env,
        ),
        "set global diff3 outside repo",
    );
    let outside_cfg = run_libra_command_with_env(
        &["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"],
        outside.path(),
        &iso_env,
    );
    assert_eq!(outside_cfg.status.code(), Some(1));
    assert_eq!(
        outside_cfg.stdout, explicit_diff3.stdout,
        "AC2: global diff3 must work outside a repository"
    );

    // AC7: known `zdiff3` config is explicitly rejected (must NOT fall back to `merge`).
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--local", "merge.conflictStyle", "zdiff3"],
            root,
            &iso_env,
        ),
        "set local zdiff3",
    );
    let zdiff3 = run_libra_command_with_env(
        &["merge-file", "-p", "ours.txt", "base.txt", "theirs.txt"],
        root,
        &iso_env,
    );
    assert_eq!(zdiff3.status.code(), Some(128), "AC7: zdiff3 must exit 128");
    assert!(zdiff3.stdout.is_empty());
    let zdiff3_err = String::from_utf8_lossy(&zdiff3.stderr);
    assert!(
        zdiff3_err.contains("zdiff3") && zdiff3_err.contains("not supported"),
        "AC7: zdiff3 must explain unsupported, got: {zdiff3_err}"
    );

    // AC6: invalid config fails FIRST even when explicit `--diff3` is passed.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--local", "merge.conflictStyle", "bogus"],
            root,
            &iso_env,
        ),
        "set local bogus",
    );
    let invalid = run_libra_command_with_env(
        &[
            "merge-file",
            "--diff3",
            "-p",
            "ours.txt",
            "base.txt",
            "theirs.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(
        invalid.status.code(),
        Some(128),
        "AC6: invalid conflictStyle must exit 128 even with --diff3"
    );
    assert!(invalid.stdout.is_empty());
    let invalid_err = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        invalid_err.contains("bogus") && invalid_err.contains("merge.conflictStyle"),
        "AC6: expected invalid conflictStyle diagnostic, got: {invalid_err}"
    );
}

// ===========================================================================
// Issue #554 M554-02: `--union` without trailing newline
// ===========================================================================

#[test]
fn issue_554_union_eof() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    let run_case =
        |flag: &str, ours: &[u8], base: &[u8], theirs: &[u8]| -> (Option<i32>, Vec<u8>) {
            fs::write(root.join("ours.txt"), ours).unwrap();
            fs::write(root.join("base.txt"), base).unwrap();
            fs::write(root.join("theirs.txt"), theirs).unwrap();
            let out = merge_file(root, &[flag, "-p"]);
            (out.status.code(), out.stdout)
        };

    // AC1 & AC2: original TC-3153 fixture -> exact bytes `line1\nline2\nline3x\nline3y`, exit 0, last byte `y`.
    let (rc, out) = run_case(
        "--union",
        b"line1\nline2\nline3x",
        b"line1\nline2\nline3",
        b"line1\nline2\nline3y",
    );
    assert_eq!(rc, Some(0), "AC2: union must exit 0");
    assert_eq!(
        out, b"line1\nline2\nline3x\nline3y",
        "AC1: exact TC-3153 bytes"
    );
    assert_eq!(
        out.last().copied(),
        Some(b'y'),
        "AC1: final byte must be 'y', not LF"
    );

    // AC3: one side empty (matches Git xmerge).
    let (rc, out) = run_case("--union", b"", b"base", b"theirs");
    assert_eq!(rc, Some(0));
    assert_eq!(out, b"theirs", "AC3: empty ours + non-LF theirs");

    let (rc, out) = run_case("--union", b"ours", b"base", b"");
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"ours\n",
        "AC3: non-LF ours + empty theirs matches Git"
    );

    // AC4: both sides already have trailing LF -> no extra or missing LF.
    let (rc, out) = run_case(
        "--union",
        b"line1\nline2\nline3x\n",
        b"line1\nline2\nline3\n",
        b"line1\nline2\nline3y\n",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\nline2\nline3x\nline3y\n",
        "AC4: both trailing LF"
    );

    // AC5: mixed LF/CRLF and CRLF without trailing newline match Git byte-for-byte.
    let (rc, out) = run_case(
        "--union",
        b"line1\r\nline2\r\nline3x",
        b"line1\r\nline2\r\nline3",
        b"line1\r\nline2\r\nline3y",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\r\nline2\r\nline3x\r\nline3y",
        "AC5: CRLF inputs insert CRLF separator"
    );

    let (rc, out) = run_case(
        "--union",
        b"line1\r\nline2\r\nline3x\r\n",
        b"line1\r\nline2\r\nline3",
        b"line1\r\nline2\r\nline3y",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\r\nline2\r\nline3x\r\nline3y",
        "AC5: ours ends with CRLF, theirs lacks EOL"
    );

    // AC6: `--ours` does not regress (no extra LF appended).
    let (rc, out) = run_case(
        "--ours",
        b"line1\nline2\nline3x",
        b"line1\nline2\nline3",
        b"line1\nline2\nline3y",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\nline2\nline3x",
        "AC6: --ours preserves raw bytes"
    );

    // AC7: `--theirs` does not regress (no extra LF appended).
    let (rc, out) = run_case(
        "--theirs",
        b"line1\nline2\nline3x",
        b"line1\nline2\nline3",
        b"line1\nline2\nline3y",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\nline2\nline3y",
        "AC7: --theirs preserves raw bytes"
    );

    // AC8: single side missing trailing LF matches Git raw input bytes (no phantom LF from markers).
    let (rc, out) = run_case(
        "--union",
        b"line1\nline2\nline3x",
        b"line1\nline2\nline3",
        b"line1\nline2\nline3y\n",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\nline2\nline3x\nline3y\n",
        "AC8: ours lacks LF, theirs has LF"
    );

    let (rc, out) = run_case(
        "--union",
        b"line1\nline2\nline3x\n",
        b"line1\nline2\nline3",
        b"line1\nline2\nline3y",
    );
    assert_eq!(rc, Some(0));
    assert_eq!(
        out, b"line1\nline2\nline3x\nline3y",
        "AC8: ours has LF, theirs lacks LF"
    );
}

fn hash_object_stdin(repo_root: &std::path::Path, content: &str) -> String {
    let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], repo_root, content);
    assert_cli_success(&out, "hash-object -w --stdin");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn snapshot_dir_files(dir: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    use std::collections::BTreeMap;
    let mut map = BTreeMap::new();
    fn walk(base: &std::path::Path, cur: &std::path::Path, out: &mut BTreeMap<String, Vec<u8>>) {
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
            if p.is_dir() {
                walk(base, &p, out);
            } else if let Ok(bytes) = fs::read(&p) {
                out.insert(rel, bytes);
            }
        }
    }
    if dir.exists() {
        walk(dir, dir, &mut map);
    }
    map
}

fn snapshot_worktree_files(
    repo_root: &std::path::Path,
) -> std::collections::BTreeMap<String, Vec<u8>> {
    use std::collections::BTreeMap;
    let mut map = BTreeMap::new();
    fn walk(base: &std::path::Path, cur: &std::path::Path, out: &mut BTreeMap<String, Vec<u8>>) {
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
            if rel == ".libra" || rel.starts_with(".libra/") {
                continue;
            }
            if p.is_dir() {
                walk(base, &p, out);
            } else if let Ok(bytes) = fs::read(&p) {
                out.insert(rel, bytes);
            }
        }
    }
    walk(repo_root, repo_root, &mut map);
    map
}

#[test]
fn issue_554_object_spec_rejections() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");

    let valid_oid = hash_object_stdin(root, "base\n");
    // Real absolute file on disk to prove rejected absolute specs never fall back to filesystem reads.
    let abs_file = root.join("real_file.txt");
    fs::write(&abs_file, b"secret\n").expect("write abs_file");
    let abs_str = abs_file.to_string_lossy().to_string();

    let assert_rejected = |args: &[&str], expected_code: &str, label: &str| {
        let out = run_libra_command(args, root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{label}: expected exit 128, got {:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{label}: stdout must be empty on rejection, got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, expected_code, "{label}: {report:?}");
    };

    // AC1: absolute path object spec rejected (never falls back to file read).
    assert_rejected(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &abs_str,
            &valid_oid,
            &valid_oid,
        ],
        "LBR-CLI-002",
        "AC1 absolute unix path",
    );
    assert_rejected(
        &[
            "merge-file",
            "--object-id",
            "-p",
            "C:/outside/file.txt",
            &valid_oid,
            &valid_oid,
        ],
        "LBR-CLI-002",
        "AC1 absolute drive path",
    );

    // AC2: index spec with `..` escaping repo rejected.
    assert_rejected(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":../outside.txt",
            &valid_oid,
            &valid_oid,
        ],
        "LBR-CLI-002",
        "AC2 leading ..",
    );
    assert_rejected(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":sub/../../escape.txt",
            &valid_oid,
            &valid_oid,
        ],
        "LBR-CLI-002",
        "AC2 nested ..",
    );

    // AC3: stage `:0:`..`:3:` index specs rejected under unified unsupported rule.
    for stage in 0..=3 {
        let spec = format!(":{stage}:orig.txt");
        assert_rejected(
            &[
                "merge-file",
                "--object-id",
                "-p",
                &spec,
                &valid_oid,
                &valid_oid,
            ],
            "LBR-UNSUPPORTED-001",
            &format!("AC3 stage :{stage}:"),
        );
    }

    // AC4: revision / tree expressions rejected.
    for rev_expr in ["HEAD:orig.txt", "HEAD^{tree}", "main~1", "HEAD"] {
        assert_rejected(
            &[
                "merge-file",
                "--object-id",
                "-p",
                rev_expr,
                &valid_oid,
                &valid_oid,
            ],
            "LBR-CLI-002",
            &format!("AC4 rev/tree {rev_expr}"),
        );
    }

    // AC5: search expressions rejected.
    for search_expr in [":/search-term", ":^/search-term"] {
        assert_rejected(
            &[
                "merge-file",
                "--object-id",
                "-p",
                search_expr,
                &valid_oid,
                &valid_oid,
            ],
            "LBR-CLI-002",
            &format!("AC5 search {search_expr}"),
        );
    }

    // AC6: `--json` object mode rejects invalid/unsupported specs cleanly with structured
    // error JSON on stderr and empty stdout (valid `--json` object merges landed in M554-14/20/22/23).
    {
        let out = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                "-p",
                ":../escape.txt",
                &valid_oid,
                &valid_oid,
            ],
            root,
        );
        assert_eq!(out.status.code(), Some(128));
        assert!(out.stdout.is_empty());
        let parsed: serde_json::Value = serde_json::from_slice(&out.stderr)
            .expect("AC6: --json rejection must emit valid JSON error on stderr");
        assert_eq!(parsed["error_code"], "LBR-CLI-002");
    }

    // AC7: `--machine` object mode rejects invalid/unsupported specs cleanly with single-line
    // NDJSON error on stderr and empty stdout (valid `--machine` object merges landed in M554-15/21/24/25).
    {
        let out = run_libra_command(
            &[
                "--machine",
                "merge-file",
                "--object-id",
                "-p",
                ":0:orig.txt",
                &valid_oid,
                &valid_oid,
            ],
            root,
        );
        assert_eq!(out.status.code(), Some(128));
        assert!(out.stdout.is_empty());
        let stderr_text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr_text.lines().count(),
            1,
            "AC7: --machine rejection must emit a single NDJSON error line on stderr: {stderr_text:?}"
        );
        let parsed: serde_json::Value = serde_json::from_str(stderr_text.trim())
            .expect("AC7: --machine rejection must emit valid NDJSON error on stderr");
        assert_eq!(parsed["error_code"], "LBR-UNSUPPORTED-001");
    }

    // AC8: deferred `--object-id` combinations (binary blob inputs and deferred diff
    // algorithms such as `patience`) still fail explicitly with LBR-UNSUPPORTED-001
    // before merging or writing (clean and conflict persistence landed in M554-09/10/11).
    let bin_oid = hash_object_stdin(root, "abc\0def");
    assert_rejected(
        &[
            "merge-file",
            "--object-id",
            &bin_oid,
            &valid_oid,
            &valid_oid,
        ],
        "LBR-UNSUPPORTED-001",
        "AC8 binary blob rejected with --object-id",
    );
    assert_rejected(
        &[
            "merge-file",
            "--object-id",
            "--diff-algorithm=patience",
            &valid_oid,
            &valid_oid,
            &valid_oid,
        ],
        "LBR-UNSUPPORTED-001",
        "AC8 deferred diff-algorithm rejected with --object-id",
    );
}

#[test]
fn issue_554_sha1_oid_clean() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init sha1 repo");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root),
        "config user.email",
    );

    // Create an initial commit so we have real index, refs, and non-blob (commit/tree) OIDs.
    fs::write(root.join("tracked.txt"), b"initial\n").expect("write tracked.txt");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit",
    );
    let commit_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    let tree_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root).stdout)
            .trim()
            .to_string();

    // Write three SHA-1 blobs matching the Git clean merge fixture.
    let base_oid = hash_object_stdin(root, "line1\nline2\nline3\n");
    let ours_oid = hash_object_stdin(root, "line1-ours\nline2\nline3\n");
    let theirs_oid = hash_object_stdin(root, "line1\nline2\nline3-theirs\n");
    let conflict_ours_oid = hash_object_stdin(root, "line1\nours-conflict\nline3\n");
    let conflict_theirs_oid = hash_object_stdin(root, "line1\ntheirs-conflict\nline3\n");

    // Capture all four read-only snapshots BEFORE running merge-file --object-id.
    let objects_before = snapshot_dir_files(&root.join(".libra/objects"));
    let index_before = fs::read(root.join(".libra/index")).expect("read index before");
    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
    let worktree_before = snapshot_worktree_files(root);

    // AC1 & AC2: three SHA-1 blob OIDs clean merge to stdout matches Git fixture and exits 0.
    let clean = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &ours_oid,
            &base_oid,
            &theirs_oid,
        ],
        root,
    );
    assert_eq!(
        clean.status.code(),
        Some(0),
        "AC2: clean SHA-1 oid merge must exit 0, stderr={}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert_eq!(
        clean.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC1: stdout must match Git clean merge fixture"
    );

    // AC3: missing OID rejected before merge.
    let missing_oid = "0123456789abcdef0123456789abcdef01234567";
    let missing_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            missing_oid,
            &base_oid,
            &theirs_oid,
        ],
        root,
    );
    assert_eq!(missing_out.status.code(), Some(128));
    assert!(missing_out.stdout.is_empty());
    let (_, missing_report) = parse_cli_error_stderr(&missing_out.stderr);
    assert_eq!(missing_report.error_code, "LBR-CLI-003");

    // AC4: non-blob OIDs (commit and tree) rejected before merge.
    for (kind, non_blob_oid) in [("commit", &commit_oid), ("tree", &tree_oid)] {
        let non_blob_out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                "-p",
                non_blob_oid,
                &base_oid,
                &theirs_oid,
            ],
            root,
        );
        assert_eq!(
            non_blob_out.status.code(),
            Some(128),
            "AC4: non-blob {kind} oid must exit 128"
        );
        assert!(non_blob_out.stdout.is_empty());
        let (_, report) = parse_cli_error_stderr(&non_blob_out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-003");
        assert!(
            report.message.contains("not a blob"),
            "AC4 {kind}: {}",
            report.message
        );
    }

    // M554-08: `-p` conflict writes conflict markers to stdout and exits 1 without mutations
    // (non-`-p` conflict persistence landed in M554-10/M554-11 and is covered by its own tests).
    let conflict_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &conflict_ours_oid,
            &base_oid,
            &conflict_theirs_oid,
        ],
        root,
    );
    assert_eq!(conflict_out.status.code(), Some(1));
    assert!(conflict_out.stderr.is_empty());
    let conflict_text = String::from_utf8_lossy(&conflict_out.stdout);
    assert!(
        conflict_text.contains(&format!("<<<<<<< {conflict_ours_oid}\n")),
        "expected ours oid marker, got: {conflict_text}"
    );
    assert!(
        conflict_text.contains(&format!(">>>>>>> {conflict_theirs_oid}\n")),
        "expected theirs oid marker, got: {conflict_text}"
    );

    // AC5-AC8: all four snapshots remain completely unchanged after `-p` object operations.
    let objects_after = snapshot_dir_files(&root.join(".libra/objects"));
    let index_after = fs::read(root.join(".libra/index")).expect("read index after");
    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let head_after = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
    let worktree_after = snapshot_worktree_files(root);

    assert_eq!(objects_before, objects_after, "AC5: object store unchanged");
    assert_eq!(index_before, index_after, "AC6: index unchanged");
    assert_eq!(refs_before, refs_after, "AC7: refs unchanged");
    assert_eq!(head_before, head_after, "AC7: HEAD unchanged");
    assert_eq!(worktree_before, worktree_after, "AC8: worktree unchanged");
}

#[test]
fn issue_554_index_objects() {
    // Set up two isolated SHA-1 repositories with identical staged path names
    // (`orig.txt`, `ours.txt`, `theirs.txt`) but different contents (AC4).
    let repo_a = tempfile::tempdir().expect("tempdir repo_a");
    let root_a = repo_a.path();
    assert_cli_success(&run_libra_command(&["init"], root_a), "init repo_a");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root_a),
        "config user.name repo_a",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root_a),
        "config user.email repo_a",
    );

    fs::write(root_a.join("orig.txt"), b"line1\nline2\nline3\n").expect("write orig.txt");
    fs::write(root_a.join("ours.txt"), b"line1-ours\nline2\nline3\n").expect("write ours.txt");
    fs::write(root_a.join("theirs.txt"), b"line1\nline2\nline3-theirs\n")
        .expect("write theirs.txt");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], root_a),
        "add repo_a files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial a", "--no-verify"], root_a),
        "commit repo_a",
    );
    // Modify worktree copies without re-staging to prove `:path` reads index blobs, not disk.
    fs::write(root_a.join("orig.txt"), b"WORKTREE-UNSTAGED-BASE\n").expect("dirty orig.txt");
    fs::write(root_a.join("ours.txt"), b"WORKTREE-UNSTAGED-OURS\n").expect("dirty ours.txt");

    let repo_b = tempfile::tempdir().expect("tempdir repo_b");
    let root_b = repo_b.path();
    assert_cli_success(&run_libra_command(&["init"], root_b), "init repo_b");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root_b),
        "config user.name repo_b",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root_b),
        "config user.email repo_b",
    );

    fs::write(root_b.join("orig.txt"), b"alpha\nbeta\ngamma\n").expect("write repo_b orig.txt");
    fs::write(root_b.join("ours.txt"), b"alpha-b\nbeta\ngamma\n").expect("write repo_b ours.txt");
    fs::write(root_b.join("theirs.txt"), b"alpha\nbeta\ngamma-b\n")
        .expect("write repo_b theirs.txt");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], root_b),
        "add repo_b files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial b", "--no-verify"], root_b),
        "commit repo_b",
    );

    // Capture all four read-only snapshots for repo_a before running merge-file --object-id.
    let objects_before = snapshot_dir_files(&root_a.join(".libra/objects"));
    let index_before = fs::read(root_a.join(".libra/index")).expect("read index before");
    let refs_before = run_libra_command(&["show-ref"], root_a).stdout;
    let head_before = run_libra_command(&["rev-parse", "HEAD"], root_a).stdout;
    let worktree_before = snapshot_worktree_files(root_a);

    // AC1 & AC2: `:orig.txt` fixture clean merge matches Git stdout and exits 0.
    let clean_a = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        root_a,
    );
    assert_eq!(
        clean_a.status.code(),
        Some(0),
        "AC2: clean index merge must exit 0, stderr={}",
        String::from_utf8_lossy(&clean_a.stderr)
    );
    assert_eq!(
        clean_a.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC1: stdout must match Git clean :orig.txt fixture"
    );

    // AC4: second isolated repository with the same staged paths reads its own index.
    let clean_b = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        root_b,
    );
    assert_eq!(
        clean_b.status.code(),
        Some(0),
        "AC4: repo_b clean index merge must exit 0, stderr={}",
        String::from_utf8_lossy(&clean_b.stderr)
    );
    assert_eq!(
        clean_b.stdout, b"alpha-b\nbeta\ngamma-b\n",
        "AC4: repo_b must read from repo_b's own index"
    );

    // AC3: path missing from the index fails before merging with exit 128 and LBR-CLI-003.
    let missing_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":missing.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        root_a,
    );
    assert_eq!(
        missing_out.status.code(),
        Some(128),
        "AC3: missing index path must exit 128"
    );
    assert!(
        missing_out.stdout.is_empty(),
        "AC3: stdout must be empty on missing index path"
    );
    let (_, missing_report) = parse_cli_error_stderr(&missing_out.stderr);
    assert_eq!(missing_report.error_code, "LBR-CLI-003");
    assert!(
        missing_report.message.contains("not in the index"),
        "AC3: unexpected error message: {}",
        missing_report.message
    );

    // AC5-AC8: all four snapshots of repo_a remain unchanged after `-p` index operations.
    let objects_after = snapshot_dir_files(&root_a.join(".libra/objects"));
    let index_after = fs::read(root_a.join(".libra/index")).expect("read index after");
    let refs_after = run_libra_command(&["show-ref"], root_a).stdout;
    let head_after = run_libra_command(&["rev-parse", "HEAD"], root_a).stdout;
    let worktree_after = snapshot_worktree_files(root_a);

    assert_eq!(objects_before, objects_after, "AC5: object store unchanged");
    assert_eq!(index_before, index_after, "AC6: index unchanged");
    assert_eq!(refs_before, refs_after, "AC7: refs unchanged");
    assert_eq!(head_before, head_after, "AC7: HEAD unchanged");
    assert_eq!(worktree_before, worktree_after, "AC8: worktree unchanged");
}

// ===========================================================================
// Issue #554 M554-06: SHA-256 clean object merge (`--object-id -p`)
// ===========================================================================

#[test]
fn issue_554_sha256_objects() {
    let repo = tempfile::tempdir().expect("tempdir sha256 repo");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256"], root),
        "init sha256 repo",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root),
        "config user.email",
    );

    fs::write(root.join("orig.txt"), b"line1\nline2\nline3\n").expect("write orig.txt");
    fs::write(root.join("ours.txt"), b"line1-ours\nline2\nline3\n").expect("write ours.txt");
    fs::write(root.join("theirs.txt"), b"line1\nline2\nline3-theirs\n").expect("write theirs.txt");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], root),
        "add sha256 files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial sha256", "--no-verify"], root),
        "commit sha256",
    );
    // Modify worktree copies without re-staging to prove `:path` reads index blobs.
    fs::write(root.join("orig.txt"), b"WORKTREE-DIRTY-BASE\n").expect("dirty orig.txt");
    fs::write(root.join("ours.txt"), b"WORKTREE-DIRTY-OURS\n").expect("dirty ours.txt");

    let base_oid = hash_object_stdin(root, "line1\nline2\nline3\n");
    let ours_oid = hash_object_stdin(root, "line1-ours\nline2\nline3\n");
    let theirs_oid = hash_object_stdin(root, "line1\nline2\nline3-theirs\n");
    assert_eq!(base_oid.len(), 64, "expected 64-hex SHA-256 blob oid");
    assert_eq!(ours_oid.len(), 64, "expected 64-hex SHA-256 blob oid");
    assert_eq!(theirs_oid.len(), 64, "expected 64-hex SHA-256 blob oid");

    // Capture all four read-only snapshots BEFORE running merge-file --object-id.
    let objects_before = snapshot_dir_files(&root.join(".libra/objects"));
    let index_before = fs::read(root.join(".libra/index")).expect("read index before");
    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
    let worktree_before = snapshot_worktree_files(root);

    // AC1 & AC3: SHA-256 OID clean merge to stdout matches Git fixture and exits 0.
    let oid_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &ours_oid,
            &base_oid,
            &theirs_oid,
        ],
        root,
    );
    assert_eq!(
        oid_out.status.code(),
        Some(0),
        "AC3: SHA-256 OID clean merge must exit 0, stderr={}",
        String::from_utf8_lossy(&oid_out.stderr)
    );
    assert_eq!(
        oid_out.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC1: SHA-256 OID stdout must match Git clean fixture"
    );

    // AC2 & AC3: SHA-256 `:path` index clean merge matches Git fixture and exits 0.
    let idx_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        root,
    );
    assert_eq!(
        idx_out.status.code(),
        Some(0),
        "AC3: SHA-256 index clean merge must exit 0, stderr={}",
        String::from_utf8_lossy(&idx_out.stderr)
    );
    assert_eq!(
        idx_out.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC2: SHA-256 index stdout must match Git clean fixture"
    );

    // AC5-AC8: all four snapshots remain completely unchanged after `-p` object operations.
    let objects_after = snapshot_dir_files(&root.join(".libra/objects"));
    let index_after = fs::read(root.join(".libra/index")).expect("read index after");
    let refs_after = run_libra_command(&["show-ref"], root).stdout;
    let head_after = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
    let worktree_after = snapshot_worktree_files(root);

    assert_eq!(objects_before, objects_after, "AC5: object store unchanged");
    assert_eq!(index_before, index_after, "AC6: index unchanged");
    assert_eq!(refs_before, refs_after, "AC7: refs unchanged");
    assert_eq!(head_before, head_after, "AC7: HEAD unchanged");
    assert_eq!(worktree_before, worktree_after, "AC8: worktree unchanged");

    // AC4: SHA-1 read-only object merge does not regress.
    let sha1_repo = tempfile::tempdir().expect("tempdir sha1 repo");
    let sha1_root = sha1_repo.path();
    assert_cli_success(&run_libra_command(&["init"], sha1_root), "init sha1 repo");
    let s1_base = hash_object_stdin(sha1_root, "a\nb\nc\n");
    let s1_ours = hash_object_stdin(sha1_root, "a1\nb\nc\n");
    let s1_theirs = hash_object_stdin(sha1_root, "a\nb\nc2\n");
    assert_eq!(s1_base.len(), 40);
    let sha1_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &s1_ours,
            &s1_base,
            &s1_theirs,
        ],
        sha1_root,
    );
    assert_eq!(sha1_out.status.code(), Some(0));
    assert_eq!(sha1_out.stdout, b"a1\nb\nc2\n");
}

// ===========================================================================
// Issue #554 M554-18: hash-kind length & format mismatch refusal
// ===========================================================================

#[test]
fn issue_554_hash_kind_mismatch() {
    // Set up an isolated SHA-1 repo and an isolated SHA-256 repo.
    let sha1_repo = tempfile::tempdir().expect("tempdir sha1 repo");
    let sha1_root = sha1_repo.path();
    assert_cli_success(&run_libra_command(&["init"], sha1_root), "init sha1 repo");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], sha1_root),
        "config user.name sha1",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], sha1_root),
        "config user.email sha1",
    );
    fs::write(sha1_root.join("orig.txt"), b"line1\nline2\nline3\n").expect("write sha1 orig");
    fs::write(sha1_root.join("ours.txt"), b"line1-ours\nline2\nline3\n").expect("write sha1 ours");
    fs::write(
        sha1_root.join("theirs.txt"),
        b"line1\nline2\nline3-theirs\n",
    )
    .expect("write sha1 theirs");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], sha1_root),
        "add sha1 files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial sha1", "--no-verify"], sha1_root),
        "commit sha1",
    );
    let sha1_base = hash_object_stdin(sha1_root, "line1\nline2\nline3\n");
    let sha1_ours = hash_object_stdin(sha1_root, "line1-ours\nline2\nline3\n");
    let sha1_theirs = hash_object_stdin(sha1_root, "line1\nline2\nline3-theirs\n");
    assert_eq!(sha1_base.len(), 40);

    let sha256_repo = tempfile::tempdir().expect("tempdir sha256 repo");
    let sha256_root = sha256_repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256"], sha256_root),
        "init sha256 repo",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], sha256_root),
        "config user.name sha256",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], sha256_root),
        "config user.email sha256",
    );
    fs::write(sha256_root.join("orig.txt"), b"line1\nline2\nline3\n").expect("write sha256 orig");
    fs::write(sha256_root.join("ours.txt"), b"line1-ours\nline2\nline3\n")
        .expect("write sha256 ours");
    fs::write(
        sha256_root.join("theirs.txt"),
        b"line1\nline2\nline3-theirs\n",
    )
    .expect("write sha256 theirs");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], sha256_root),
        "add sha256 files",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "initial sha256", "--no-verify"],
            sha256_root,
        ),
        "commit sha256",
    );
    let sha256_base = hash_object_stdin(sha256_root, "line1\nline2\nline3\n");
    let sha256_ours = hash_object_stdin(sha256_root, "line1-ours\nline2\nline3\n");
    let sha256_theirs = hash_object_stdin(sha256_root, "line1\nline2\nline3-theirs\n");
    assert_eq!(sha256_base.len(), 64);

    // Snapshot all four surfaces of BOTH primary repos before mismatch probes.
    let sha1_objects_before = snapshot_dir_files(&sha1_root.join(".libra/objects"));
    let sha1_index_before = fs::read(sha1_root.join(".libra/index")).expect("read sha1 index");
    let sha1_refs_before = run_libra_command(&["show-ref"], sha1_root).stdout;
    let sha1_head_before = run_libra_command(&["rev-parse", "HEAD"], sha1_root).stdout;
    let sha1_worktree_before = snapshot_worktree_files(sha1_root);

    let sha256_objects_before = snapshot_dir_files(&sha256_root.join(".libra/objects"));
    let sha256_index_before =
        fs::read(sha256_root.join(".libra/index")).expect("read sha256 index");
    let sha256_refs_before = run_libra_command(&["show-ref"], sha256_root).stdout;
    let sha256_head_before = run_libra_command(&["rev-parse", "HEAD"], sha256_root).stdout;
    let sha256_worktree_before = snapshot_worktree_files(sha256_root);

    let assert_refused_128 =
        |cwd: &std::path::Path, args: &[&str], expected_code: &str, label: &str| {
            let out = run_libra_command(args, cwd);
            assert_eq!(
                out.status.code(),
                Some(128),
                "{label}: expected exit 128, got {:?}, stderr={}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.stdout.is_empty(),
                "{label}: stdout must be empty on refusal, got {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
            let (_, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(report.error_code, expected_code, "{label}: {report:?}");
        };

    // AC1: SHA-1 repo refuses 64-char SHA-256 OID before merge (exit 128).
    assert_refused_128(
        sha1_root,
        &[
            "merge-file",
            "--object-id",
            "-p",
            &sha256_ours,
            &sha1_base,
            &sha1_theirs,
        ],
        "LBR-CLI-002",
        "AC1: SHA-1 repo + 64-char SHA-256 oid",
    );
    // Also refuse illegal hex length (39 chars) in SHA-1 repo.
    assert_refused_128(
        sha1_root,
        &[
            "merge-file",
            "--object-id",
            "-p",
            &sha1_ours[..39],
            &sha1_base,
            &sha1_theirs,
        ],
        "LBR-CLI-002",
        "AC1: SHA-1 repo + 39-char hex",
    );

    // AC2: SHA-256 repo refuses 40-char SHA-1 OID before merge (exit 128).
    assert_refused_128(
        sha256_root,
        &[
            "merge-file",
            "--object-id",
            "-p",
            &sha1_ours,
            &sha256_base,
            &sha256_theirs,
        ],
        "LBR-CLI-002",
        "AC2: SHA-256 repo + 40-char SHA-1 oid",
    );
    // Also refuse illegal hex length (63 chars) in SHA-256 repo.
    assert_refused_128(
        sha256_root,
        &[
            "merge-file",
            "--object-id",
            "-p",
            &sha256_ours[..63],
            &sha256_base,
            &sha256_theirs,
        ],
        "LBR-CLI-002",
        "AC2: SHA-256 repo + 63-char hex",
    );

    // AC3: SHA-1 repo `:path` + mismatched 64-char OID rejected before merge;
    // AND a SHA-1 repo with a mismatched SHA-256 index file refuses `:path` with exit 128.
    assert_refused_128(
        sha1_root,
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            &sha256_base,
            ":theirs.txt",
        ],
        "LBR-CLI-002",
        "AC3: SHA-1 repo :path mixed with 64-char oid",
    );
    let sha1_bad_idx_repo = tempfile::tempdir().expect("tempdir sha1 bad index");
    assert_cli_success(
        &run_libra_command(&["init"], sha1_bad_idx_repo.path()),
        "init sha1 bad index repo",
    );
    // Drop the valid SHA-256 index binary into the SHA-1 repo to verify index
    // loading strictly enforces SHA-1 hash kind.
    fs::write(
        sha1_bad_idx_repo.path().join(".libra/index"),
        &sha256_index_before,
    )
    .expect("write mismatched sha256 index into sha1 repo");
    assert_refused_128(
        sha1_bad_idx_repo.path(),
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        "LBR-REPO-002",
        "AC3: SHA-1 repo loading SHA-256 index for :path",
    );

    // AC4: SHA-256 repo `:path` + mismatched 40-char OID rejected before merge;
    // AND a SHA-256 repo with a mismatched SHA-1 index file refuses `:path` with exit 128.
    assert_refused_128(
        sha256_root,
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            &sha1_base,
            ":theirs.txt",
        ],
        "LBR-CLI-002",
        "AC4: SHA-256 repo :path mixed with 40-char oid",
    );
    let sha256_bad_idx_repo = tempfile::tempdir().expect("tempdir sha256 bad index");
    assert_cli_success(
        &run_libra_command(
            &["init", "--object-format=sha256"],
            sha256_bad_idx_repo.path(),
        ),
        "init sha256 bad index repo",
    );
    fs::write(
        sha256_bad_idx_repo.path().join(".libra/index"),
        &sha1_index_before,
    )
    .expect("write mismatched sha1 index into sha256 repo");
    assert_refused_128(
        sha256_bad_idx_repo.path(),
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        "LBR-REPO-002",
        "AC4: SHA-256 repo loading SHA-1 index for :path",
    );

    // AC5-AC8: all four snapshots remain completely unchanged on BOTH repos.
    assert_eq!(
        sha1_objects_before,
        snapshot_dir_files(&sha1_root.join(".libra/objects")),
        "AC5: SHA-1 object store unchanged"
    );
    assert_eq!(
        sha1_index_before,
        fs::read(sha1_root.join(".libra/index")).expect("read sha1 index after"),
        "AC6: SHA-1 index unchanged"
    );
    assert_eq!(
        sha1_refs_before,
        run_libra_command(&["show-ref"], sha1_root).stdout,
        "AC7: SHA-1 refs unchanged"
    );
    assert_eq!(
        sha1_head_before,
        run_libra_command(&["rev-parse", "HEAD"], sha1_root).stdout,
        "AC7: SHA-1 HEAD unchanged"
    );
    assert_eq!(
        sha1_worktree_before,
        snapshot_worktree_files(sha1_root),
        "AC8: SHA-1 worktree unchanged"
    );

    assert_eq!(
        sha256_objects_before,
        snapshot_dir_files(&sha256_root.join(".libra/objects")),
        "AC5: SHA-256 object store unchanged"
    );
    assert_eq!(
        sha256_index_before,
        fs::read(sha256_root.join(".libra/index")).expect("read sha256 index after"),
        "AC6: SHA-256 index unchanged"
    );
    assert_eq!(
        sha256_refs_before,
        run_libra_command(&["show-ref"], sha256_root).stdout,
        "AC7: SHA-256 refs unchanged"
    );
    assert_eq!(
        sha256_head_before,
        run_libra_command(&["rev-parse", "HEAD"], sha256_root).stdout,
        "AC7: SHA-256 HEAD unchanged"
    );
    assert_eq!(
        sha256_worktree_before,
        snapshot_worktree_files(sha256_root),
        "AC8: SHA-256 worktree unchanged"
    );
}

// ===========================================================================
// Issue #554 M554-08: `--object-id -p` conflict output (TC-3141 & TC-3142)
// ===========================================================================

#[test]
fn issue_554_object_conflicts_stdout() {
    let repo = tempfile::tempdir().expect("tempdir conflict object repo");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root),
        "config user.email",
    );

    // Stage conflicting variants (`orig.txt`, `new2.txt`, `new3.txt`), then dirty
    // worktree copies to ensure `--object-id` reads index blobs, not worktree files.
    fs::write(root.join("orig.txt"), b"line1\norig\nline3\n").expect("write orig.txt");
    fs::write(root.join("new2.txt"), b"line1\nours\nline3\n").expect("write new2.txt");
    fs::write(root.join("new3.txt"), b"line1\ntheirs\nline3\n").expect("write new3.txt");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "new2.txt", "new3.txt"], root),
        "add conflict inputs",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit",
    );
    fs::write(root.join("new2.txt"), b"DIRTY-WORKTREE\n").expect("dirty new2.txt");

    let orig_oid = hash_object_stdin(root, "line1\norig\nline3\n");
    let new2_oid = hash_object_stdin(root, "line1\nours\nline3\n");
    let new3_oid = hash_object_stdin(root, "line1\ntheirs\nline3\n");

    // Capture all four read-only snapshots BEFORE running `--object-id -p` conflict merges.
    let objects_before = snapshot_dir_files(&root.join(".libra/objects"));
    let index_before = fs::read(root.join(".libra/index")).expect("read index before");
    let refs_before = run_libra_command(&["show-ref"], root).stdout;
    let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
    let worktree_before = snapshot_worktree_files(root);

    // AC1 & AC2 (TC-3141): default labels with `:path` specs match Git byte-for-byte and exit 1.
    let tc3141 = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":new2.txt",
            ":orig.txt",
            ":new3.txt",
        ],
        root,
    );
    assert_eq!(
        tc3141.status.code(),
        Some(1),
        "AC2: TC-3141 conflict must exit 1, stderr={}",
        String::from_utf8_lossy(&tc3141.stderr)
    );
    assert!(
        tc3141.stderr.is_empty(),
        "AC2: TC-3141 conflict must stay silent on stderr, got: {}",
        String::from_utf8_lossy(&tc3141.stderr)
    );
    let expected_tc3141 = "\
line1
<<<<<<< :new2.txt
ours
=======
theirs
>>>>>>> :new3.txt
line3
";
    assert_eq!(
        stdout_str(&tc3141),
        expected_tc3141,
        "AC1: TC-3141 default-label conflict output must match Git byte-for-byte"
    );

    // Also verify default labels with raw blob OIDs match Git byte-for-byte.
    let oid_conflict = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &new2_oid,
            &orig_oid,
            &new3_oid,
        ],
        root,
    );
    assert_eq!(oid_conflict.status.code(), Some(1));
    assert!(oid_conflict.stderr.is_empty());
    let expected_oid_conflict =
        format!("line1\n<<<<<<< {new2_oid}\nours\n=======\ntheirs\n>>>>>>> {new3_oid}\nline3\n");
    assert_eq!(stdout_str(&oid_conflict), expected_oid_conflict);

    // AC3 & AC4 (TC-3142): three custom `-L` labels match Git byte-for-byte and exit 1.
    let tc3142 = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            "-L",
            "label1",
            "-L",
            "label2",
            "-L",
            "label3",
            ":new2.txt",
            ":orig.txt",
            ":new3.txt",
        ],
        root,
    );
    assert_eq!(
        tc3142.status.code(),
        Some(1),
        "AC4: TC-3142 conflict must exit 1, stderr={}",
        String::from_utf8_lossy(&tc3142.stderr)
    );
    assert!(tc3142.stderr.is_empty());
    let expected_tc3142 = "\
line1
<<<<<<< label1
ours
=======
theirs
>>>>>>> label3
line3
";
    assert_eq!(
        stdout_str(&tc3142),
        expected_tc3142,
        "AC3: TC-3142 custom-label conflict output must match Git byte-for-byte"
    );

    // Also check `--diff3` with all three `-L` labels exercises the middle label (`label2`).
    let tc3142_diff3 = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            "--diff3",
            "-L",
            "label1",
            "-L",
            "label2",
            "-L",
            "label3",
            ":new2.txt",
            ":orig.txt",
            ":new3.txt",
        ],
        root,
    );
    assert_eq!(tc3142_diff3.status.code(), Some(1));
    assert!(tc3142_diff3.stderr.is_empty());
    let expected_tc3142_diff3 = "\
line1
<<<<<<< label1
ours
||||||| label2
orig
=======
theirs
>>>>>>> label3
line3
";
    assert_eq!(stdout_str(&tc3142_diff3), expected_tc3142_diff3);

    // AC5-AC8: all four snapshots remain completely unchanged after `-p` conflict runs.
    assert_eq!(
        objects_before,
        snapshot_dir_files(&root.join(".libra/objects")),
        "AC5: object store unchanged"
    );
    assert_eq!(
        index_before,
        fs::read(root.join(".libra/index")).expect("read index after"),
        "AC6: index unchanged"
    );
    assert_eq!(
        refs_before,
        run_libra_command(&["show-ref"], root).stdout,
        "AC7: refs unchanged"
    );
    assert_eq!(
        head_before,
        run_libra_command(&["rev-parse", "HEAD"], root).stdout,
        "AC7: HEAD unchanged"
    );
    assert_eq!(
        worktree_before,
        snapshot_worktree_files(root),
        "AC8: worktree unchanged"
    );
}

// ===========================================================================
// Issue #554 M554-05: ZEALOUS & ALNUM conflict hunk refinement
// ===========================================================================

#[test]
fn issue_554_conflict_refinement() {
    use super::run_libra_command_with_env;

    let env_dir = tempfile::tempdir().expect("isolated config env");
    let home = env_dir.path().join("home");
    let xdg = env_dir.path().join("xdg");
    let global_dir = env_dir.path().join("global");
    let system_dir = env_dir.path().join("system");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    fs::create_dir_all(&system_dir).unwrap();
    let global_db = global_dir.join("config.db");
    let system_db = system_dir.join("config.db");
    let home_s = home.to_string_lossy().into_owned();
    let xdg_s = xdg.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let iso_env: [(&str, &str); 4] = [
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &xdg_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
    ];

    let repo = tempfile::tempdir().expect("repo");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], root, &iso_env),
        "init repo",
    );

    // Exact t6403-merge-file.sh (1630431f32) fixtures: new5..new9.
    let new5 = "\
Dominus regit me,
et nihil mihi deerit.
In loco pascuae ibi me collocavit,
super aquam refectionis educavit me;
animam meam convertit,
deduxit me super semitas jusitiae,
propter nomen suum.
Nam et si ambulavero in medio umbrae mortis,
non timebo mala, quoniam TU mecum es:
virga tua et baculus tuus ipsa me consolata sunt.
";
    let new6 = new5
        .replace("deerit.\n", "deerit;\n")
        .replace("me;\n", "me.\n");
    let new7 = new5
        .replace("deerit.\n", "deerit,\n")
        .replace("me;\n", "me,\n");
    let new8 = new6
        .replace("deerit;", "deerit;\n\n\n\n")
        .replace("locavit,", "locavit;");
    let new9 = new7
        .replace("deerit,", "deerit,\n\n\n\n")
        .replace("locavit,", "locavit --");

    fs::write(root.join("new5.txt"), new5).unwrap();
    fs::write(root.join("new6.txt"), &new6).unwrap();
    fs::write(root.join("new7.txt"), &new7).unwrap();
    fs::write(root.join("new8.txt"), &new8).unwrap();
    fs::write(root.join("new9.txt"), &new9).unwrap();

    // AC1: MERGE_ZEALOUS simplifies non-conflicts (new6 new5 new7) -> 1 conflict block matching Git.
    let expected_zealous = "\
Dominus regit me,
<<<<<<< new6.txt
et nihil mihi deerit;
In loco pascuae ibi me collocavit,
super aquam refectionis educavit me.
=======
et nihil mihi deerit,
In loco pascuae ibi me collocavit,
super aquam refectionis educavit me,
>>>>>>> new7.txt
animam meam convertit,
deduxit me super semitas jusitiae,
propter nomen suum.
Nam et si ambulavero in medio umbrae mortis,
non timebo mala, quoniam TU mecum es:
virga tua et baculus tuus ipsa me consolata sunt.
";
    let zealous = run_libra_command_with_env(
        &["merge-file", "-p", "new6.txt", "new5.txt", "new7.txt"],
        root,
        &iso_env,
    );
    assert_eq!(zealous.status.code(), Some(1), "AC1: ZEALOUS exits 1");
    assert_eq!(
        stdout_str(&zealous),
        expected_zealous,
        "AC1: ZEALOUS output must match Git byte-for-byte"
    );
    assert_eq!(
        stdout_str(&zealous).matches("=======\n").count(),
        1,
        "AC1: ZEALOUS must produce exactly 1 conflict separator"
    );

    // AC2: ZEALOUS_ALNUM (new8 new5 new9) -> 1 conflict block matching Git.
    let expected_alnum = "\
Dominus regit me,
<<<<<<< new8.txt
et nihil mihi deerit;




In loco pascuae ibi me collocavit;
super aquam refectionis educavit me.
=======
et nihil mihi deerit,




In loco pascuae ibi me collocavit --
super aquam refectionis educavit me,
>>>>>>> new9.txt
animam meam convertit,
deduxit me super semitas jusitiae,
propter nomen suum.
Nam et si ambulavero in medio umbrae mortis,
non timebo mala, quoniam TU mecum es:
virga tua et baculus tuus ipsa me consolata sunt.
";
    let alnum = run_libra_command_with_env(
        &["merge-file", "-p", "new8.txt", "new5.txt", "new9.txt"],
        root,
        &iso_env,
    );
    assert_eq!(alnum.status.code(), Some(1), "AC2: ZEALOUS_ALNUM exits 1");
    assert_eq!(
        stdout_str(&alnum),
        expected_alnum,
        "AC2: ZEALOUS_ALNUM output must match Git byte-for-byte"
    );
    assert_eq!(
        stdout_str(&alnum).matches("=======\n").count(),
        1,
        "AC2: ZEALOUS_ALNUM must produce exactly 1 conflict separator"
    );

    // AC3: TC-3148 local `merge.conflictStyle=diff3` matches upstream diff3 expect byte-for-byte.
    let expected_diff3 = "\
Dominus regit me,
<<<<<<< new8.txt
et nihil mihi deerit;




In loco pascuae ibi me collocavit;
super aquam refectionis educavit me.
||||||| new5.txt
et nihil mihi deerit.
In loco pascuae ibi me collocavit,
super aquam refectionis educavit me;
=======
et nihil mihi deerit,




In loco pascuae ibi me collocavit --
super aquam refectionis educavit me,
>>>>>>> new9.txt
animam meam convertit,
deduxit me super semitas jusitiae,
propter nomen suum.
Nam et si ambulavero in medio umbrae mortis,
non timebo mala, quoniam TU mecum es:
virga tua et baculus tuus ipsa me consolata sunt.
";
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--local", "merge.conflictStyle", "diff3"],
            root,
            &iso_env,
        ),
        "set local diff3",
    );
    let tc3148 = run_libra_command_with_env(
        &["merge-file", "-p", "new8.txt", "new5.txt", "new9.txt"],
        root,
        &iso_env,
    );
    assert_eq!(tc3148.status.code(), Some(1));
    assert_eq!(
        stdout_str(&tc3148),
        expected_diff3,
        "AC3: TC-3148 repo config diff3 must match upstream fixture"
    );

    // AC5: TC-3150 config diff3 + `--marker-size=10` matches upstream fixture byte-for-byte.
    let expected_ms10 = "\
Dominus regit me,
<<<<<<<<<< new8.txt
et nihil mihi deerit;




In loco pascuae ibi me collocavit;
super aquam refectionis educavit me.
|||||||||| new5.txt
et nihil mihi deerit.
In loco pascuae ibi me collocavit,
super aquam refectionis educavit me;
==========
et nihil mihi deerit,




In loco pascuae ibi me collocavit --
super aquam refectionis educavit me,
>>>>>>>>>> new9.txt
animam meam convertit,
deduxit me super semitas jusitiae,
propter nomen suum.
Nam et si ambulavero in medio umbrae mortis,
non timebo mala, quoniam TU mecum es:
virga tua et baculus tuus ipsa me consolata sunt.
";
    let tc3150 = run_libra_command_with_env(
        &[
            "merge-file",
            "-p",
            "--marker-size=10",
            "new8.txt",
            "new5.txt",
            "new9.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(tc3150.status.code(), Some(1));
    assert_eq!(
        stdout_str(&tc3150),
        expected_ms10,
        "AC5: TC-3150 config diff3 + marker-size=10 must match upstream fixture"
    );

    // AC4: TC-3149 outside-repo global `merge.conflictStyle=diff3` matches upstream nongit fixture.
    let outside = tempfile::tempdir().expect("outside dir");
    fs::write(
        outside.path().join("nongit-base"),
        "line1\noriginal\nline3\n",
    )
    .unwrap();
    fs::write(outside.path().join("nongit-ours"), "line1\nours\nline3\n").unwrap();
    fs::write(
        outside.path().join("nongit-theirs"),
        "line1\ntheirs\nline3\n",
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--global", "merge.conflictStyle", "diff3"],
            outside.path(),
            &iso_env,
        ),
        "set global diff3",
    );
    let expected_nongit = "\
line1
<<<<<<< ours
ours
||||||| base
original
=======
theirs
>>>>>>> theirs
line3
";
    let tc3149 = run_libra_command_with_env(
        &[
            "merge-file",
            "-p",
            "-L",
            "ours",
            "-L",
            "base",
            "-L",
            "theirs",
            "nongit-ours",
            "nongit-base",
            "nongit-theirs",
        ],
        outside.path(),
        &iso_env,
    );
    assert_eq!(tc3149.status.code(), Some(1));
    assert_eq!(
        stdout_str(&tc3149),
        expected_nongit,
        "AC4: TC-3149 outside-repo global diff3 must match upstream fixture"
    );

    // AC7 & AC8: `--ours` and `--theirs` do not regress on the refined fixtures.
    let ours_out = run_libra_command_with_env(
        &[
            "merge-file",
            "-p",
            "--ours",
            "new6.txt",
            "new5.txt",
            "new7.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(ours_out.status.code(), Some(0));
    assert_eq!(stdout_str(&ours_out), new6, "AC7: --ours must keep ours");

    let theirs_out = run_libra_command_with_env(
        &[
            "merge-file",
            "-p",
            "--theirs",
            "new6.txt",
            "new5.txt",
            "new7.txt",
        ],
        root,
        &iso_env,
    );
    assert_eq!(theirs_out.status.code(), Some(0));
    assert_eq!(
        stdout_str(&theirs_out),
        new7,
        "AC8: --theirs must keep theirs"
    );

    // AC6: Long alphanumeric context (> 3 lines with alnum) still splits into two conflicts.
    let split_dir = tempfile::tempdir().expect("split dir");
    write_inputs(
        split_dir.path(),
        "top\nOURS-A\nc1\nc2\nc3\nc4\nOURS-B\nbottom\n",
        "top\nbase-a\nbase-b\nbottom\n",
        "top\nTHEIRS-A\nc1\nc2\nc3\nc4\nTHEIRS-B\nbottom\n",
    );
    let split = merge_file(split_dir.path(), &["-p"]);
    assert_eq!(split.status.code(), Some(1));
    assert_eq!(
        stdout_str(&split).matches("=======\n").count(),
        2,
        "AC6: 4 alphanumeric lines must still separate two conflicts"
    );
}

// ===========================================================================
// Issue #554 M554-04: three-way `--diff-algorithm` (`myers` / `histogram`)
// ===========================================================================

#[test]
fn issue_554_merge_algorithms() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // Exact t6403-merge-file.sh (1630431f32) C fixture: base.c, ours.c, theirs.c.
    let base_c = "\
int f(int x, int y)
{
\tif (x == 0)
\t{
\t\treturn y;
\t}
\treturn x;
}

int g(size_t u)
{
\twhile (u < 30)
\t{
\t\tu++;
\t}
\treturn u;
}
";
    let ours_c = "\
int g(size_t u)
{
\twhile (u < 30)
\t{
\t\tu++;
\t}
\treturn u;
}

int h(int x, int y, int z)
{
\tif (z == 0)
\t{
\t\treturn x;
\t}
\treturn y;
}
";
    let theirs_c = "\
int f(int x, int y)
{
\tif (x == 0)
\t{
\t\treturn y;
\t}
\treturn x;
}

int g(size_t u)
{
\twhile (u > 34)
\t{
\t\tu--;
\t}
\treturn u;
}
";
    fs::write(root.join("base.c"), base_c).unwrap();
    fs::write(root.join("ours.c"), ours_c).unwrap();
    fs::write(root.join("theirs.c"), theirs_c).unwrap();

    let expect_myers = "\
int g(size_t u)
{
\twhile (u < 30)
\t{
\t\tu++;
\t}
\treturn u;
}

int h(int x, int y, int z)
{
<<<<<<< ours.c
\tif (z == 0)
||||||| base.c
\twhile (u < 30)
=======
\twhile (u > 34)
>>>>>>> theirs.c
\t{
<<<<<<< ours.c
\t\treturn x;
||||||| base.c
\t\tu++;
=======
\t\tu--;
>>>>>>> theirs.c
\t}
\treturn y;
}
";
    let expect_histogram = "\
int g(size_t u)
{
\twhile (u > 34)
\t{
\t\tu--;
\t}
\treturn u;
}

int h(int x, int y, int z)
{
\tif (z == 0)
\t{
\t\treturn x;
\t}
\treturn y;
}
";

    // AC4: histogram expected output differs from myers expected output.
    assert_ne!(expect_myers, expect_histogram);

    // AC1 & AC2: `--diff-algorithm myers` on `-p --diff3` C fixture matches expect.c and exits 1.
    let myers = run_libra_command(
        &[
            "merge-file",
            "-p",
            "--diff3",
            "--diff-algorithm",
            "myers",
            "ours.c",
            "base.c",
            "theirs.c",
        ],
        root,
    );
    assert_eq!(myers.status.code(), Some(1), "AC2: myers must exit 1");
    assert_eq!(
        stdout_str(&myers),
        expect_myers,
        "AC1: myers output must match upstream expect.c byte-for-byte"
    );

    // AC3 & AC5: `--diff-algorithm histogram` on `-p --diff3` C fixture matches expect.c and exits 0.
    let histogram = run_libra_command(
        &[
            "merge-file",
            "-p",
            "--diff3",
            "--diff-algorithm",
            "histogram",
            "ours.c",
            "base.c",
            "theirs.c",
        ],
        root,
    );
    assert_eq!(
        histogram.status.code(),
        Some(0),
        "AC5: histogram must merge cleanly and exit 0, stderr={}",
        String::from_utf8_lossy(&histogram.stderr)
    );
    assert_eq!(
        stdout_str(&histogram),
        expect_histogram,
        "AC3: histogram output must match upstream expect.c byte-for-byte"
    );

    // AC6: invalid algorithm rejected BEFORE writing `<current>`, honoring machine error contract.
    let invalid = run_libra_command(
        &[
            "--machine",
            "merge-file",
            "--diff-algorithm=bogus",
            "ours.c",
            "base.c",
            "theirs.c",
        ],
        root,
    );
    assert_eq!(
        invalid.status.code(),
        Some(129),
        "AC6: invalid diff-algorithm must exit 129"
    );
    assert!(invalid.stdout.is_empty());
    let invalid_stderr = String::from_utf8_lossy(&invalid.stderr);
    let parsed: serde_json::Value = serde_json::from_str(invalid_stderr.trim())
        .unwrap_or_else(|err| panic!("AC6: invalid machine error JSON ({err}): {invalid_stderr}"));
    assert_eq!(parsed["error_code"], "LBR-CLI-002");
    assert_eq!(parsed["exit_code"], 129);
    assert_eq!(
        fs::read_to_string(root.join("ours.c")).unwrap(),
        ours_c,
        "AC6: ours.c must remain untouched when algorithm validation fails"
    );

    // Deferred algorithms (`minimal`, `patience`) explicitly rejected with LBR-UNSUPPORTED-001.
    for deferred in ["minimal", "patience"] {
        let out = run_libra_command(
            &[
                "merge-file",
                "-p",
                "--diff-algorithm",
                deferred,
                "ours.c",
                "base.c",
                "theirs.c",
            ],
            root,
        );
        assert_eq!(out.status.code(), Some(128));
        assert!(out.stdout.is_empty());
        let (_, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
    }

    // AC7 & AC8: omitting `--diff-algorithm` keeps default merge behavior unchanged.
    write_inputs(root, "a\nOURS\nc\n", "a\nb\nc\n", "a\nTHEIRS\nc\n");
    let default_out = merge_file(root, &["-p"]);
    assert_eq!(default_out.status.code(), Some(1));
    assert_eq!(
        stdout_str(&default_out),
        "a\n<<<<<<< ours.txt\nOURS\n=======\nTHEIRS\n>>>>>>> theirs.txt\nc\n"
    );
}

// ===========================================================================
// Issue #554 M554-17: SHA-1 linked worktree object read (`--object-id -p`)
// ===========================================================================

#[test]
fn issue_554_linked_objects() {
    let base_dir = tempfile::tempdir().expect("tempdir sha1 linked worktree");
    let main_root = base_dir.path().join("main");
    let linked_root = base_dir.path().join("wt1");
    fs::create_dir_all(&main_root).expect("create main_root");

    assert_cli_success(&run_libra_command(&["init"], &main_root), "init sha1 main");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], &main_root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], &main_root),
        "config user.email",
    );

    // Stage and commit MAIN-specific contents so any accidental fallback to main's
    // index produces blatantly different output from the linked worktree's index.
    fs::write(main_root.join("orig.txt"), b"main-1\nmain-2\nmain-3\n").expect("write main orig");
    fs::write(main_root.join("ours.txt"), b"main-1-ours\nmain-2\nmain-3\n")
        .expect("write main ours");
    fs::write(
        main_root.join("theirs.txt"),
        b"main-1\nmain-2\nmain-3-theirs\n",
    )
    .expect("write main theirs");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], &main_root),
        "add main files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main initial", "--no-verify"], &main_root),
        "commit main",
    );

    // Create linked worktree `wt1`.
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt1",
                "--path",
                linked_root.to_str().expect("linked_root utf-8"),
            ],
            &main_root,
        ),
        "worktree add wt1",
    );

    // Stage DIFFERENT contents in the linked worktree's own index, then dirty the
    // linked worktree's files on disk so `:path` must read the linked index.
    fs::write(linked_root.join("orig.txt"), b"line1\nline2\nline3\n").expect("write wt orig");
    fs::write(linked_root.join("ours.txt"), b"line1-ours\nline2\nline3\n").expect("write wt ours");
    fs::write(
        linked_root.join("theirs.txt"),
        b"line1\nline2\nline3-theirs\n",
    )
    .expect("write wt theirs");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], &linked_root),
        "stage wt1 files",
    );
    fs::write(linked_root.join("orig.txt"), b"DIRTY-WT-ORIG\n").expect("dirty wt orig");
    fs::write(linked_root.join("ours.txt"), b"DIRTY-WT-OURS\n").expect("dirty wt ours");

    // Create three SHA-1 blobs in the shared object store for the OID clean check.
    let base_oid = hash_object_stdin(&linked_root, "wt-a\nwt-b\nwt-c\n");
    let ours_oid = hash_object_stdin(&linked_root, "wt-a-ours\nwt-b\nwt-c\n");
    let theirs_oid = hash_object_stdin(&linked_root, "wt-a\nwt-b\nwt-c-theirs\n");
    assert_eq!(base_oid.len(), 40);
    assert_eq!(ours_oid.len(), 40);
    assert_eq!(theirs_oid.len(), 40);

    // Snapshot all four surfaces BEFORE running `merge-file --object-id -p` in `wt1`.
    let linked_index_path = linked_root.join(".libra/index");
    assert!(
        linked_index_path.is_file(),
        "expected per-worktree index at {}",
        linked_index_path.display()
    );
    let main_index_before = fs::read(main_root.join(".libra/index")).expect("read main index");
    let objects_before = snapshot_dir_files(&main_root.join(".libra/objects"));
    let linked_index_before = fs::read(&linked_index_path).expect("read wt1 index before");
    assert_ne!(
        linked_index_before, main_index_before,
        "linked worktree index must differ from main worktree index"
    );
    let refs_before = run_libra_command(&["show-ref"], &linked_root).stdout;
    let head_before = run_libra_command(&["rev-parse", "HEAD"], &linked_root).stdout;
    let worktree_before = snapshot_worktree_files(&linked_root);

    // AC1 & AC2: `:path` in SHA-1 linked worktree reads wt1's own index (not main's) and exits 0.
    let idx_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        &linked_root,
    );
    assert_eq!(
        idx_out.status.code(),
        Some(0),
        "AC2: SHA-1 linked worktree :path clean merge must exit 0, stderr={}",
        String::from_utf8_lossy(&idx_out.stderr)
    );
    assert_eq!(
        idx_out.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC1: SHA-1 linked worktree :path must read wt1's index, not main's"
    );

    // AC3 & AC4: raw SHA-1 blob OIDs in linked worktree read shared object store and exit 0.
    let oid_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &ours_oid,
            &base_oid,
            &theirs_oid,
        ],
        &linked_root,
    );
    assert_eq!(
        oid_out.status.code(),
        Some(0),
        "AC4: SHA-1 linked worktree OID clean merge must exit 0, stderr={}",
        String::from_utf8_lossy(&oid_out.stderr)
    );
    assert_eq!(
        oid_out.stdout, b"wt-a-ours\nwt-b\nwt-c-theirs\n",
        "AC3: SHA-1 linked worktree OID stdout must match Git"
    );

    // AC5-AC8: all four snapshots remain completely unchanged after `-p` runs.
    assert_eq!(
        objects_before,
        snapshot_dir_files(&main_root.join(".libra/objects")),
        "AC5: shared object store unchanged"
    );
    assert_eq!(
        linked_index_before,
        fs::read(&linked_index_path).expect("read wt1 index after"),
        "AC6: linked worktree index unchanged"
    );
    assert_eq!(
        refs_before,
        run_libra_command(&["show-ref"], &linked_root).stdout,
        "AC7: refs unchanged"
    );
    assert_eq!(
        head_before,
        run_libra_command(&["rev-parse", "HEAD"], &linked_root).stdout,
        "AC7: HEAD unchanged"
    );
    assert_eq!(
        worktree_before,
        snapshot_worktree_files(&linked_root),
        "AC8: linked worktree files unchanged"
    );
}

// ===========================================================================
// Issue #554 M554-19: SHA-256 linked worktree object read (`--object-id -p`)
// ===========================================================================

#[test]
fn issue_554_linked_objects_sha256() {
    let base_dir = tempfile::tempdir().expect("tempdir sha256 linked worktree");
    let main_root = base_dir.path().join("main");
    let linked_root = base_dir.path().join("wt256");
    fs::create_dir_all(&main_root).expect("create main_root");

    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256"], &main_root),
        "init sha256 main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], &main_root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], &main_root),
        "config user.email",
    );

    // Stage and commit MAIN-specific SHA-256 contents to verify isolation from wt256's index.
    fs::write(
        main_root.join("orig.txt"),
        b"main256-1\nmain256-2\nmain256-3\n",
    )
    .expect("write main orig");
    fs::write(
        main_root.join("ours.txt"),
        b"main256-1-ours\nmain256-2\nmain256-3\n",
    )
    .expect("write main ours");
    fs::write(
        main_root.join("theirs.txt"),
        b"main256-1\nmain256-2\nmain256-3-theirs\n",
    )
    .expect("write main theirs");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], &main_root),
        "add sha256 main files",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "main sha256 initial", "--no-verify"],
            &main_root,
        ),
        "commit sha256 main",
    );

    // Create linked worktree `wt256`.
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt256",
                "--path",
                linked_root.to_str().expect("linked_root utf-8"),
            ],
            &main_root,
        ),
        "worktree add wt256",
    );

    // Stage DIFFERENT contents in wt256's own SHA-256 index and dirty working tree files.
    fs::write(linked_root.join("orig.txt"), b"line1\nline2\nline3\n").expect("write wt orig");
    fs::write(linked_root.join("ours.txt"), b"line1-ours\nline2\nline3\n").expect("write wt ours");
    fs::write(
        linked_root.join("theirs.txt"),
        b"line1\nline2\nline3-theirs\n",
    )
    .expect("write wt theirs");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], &linked_root),
        "stage wt256 files",
    );
    fs::write(linked_root.join("orig.txt"), b"DIRTY-WT256-ORIG\n").expect("dirty wt256 orig");
    fs::write(linked_root.join("ours.txt"), b"DIRTY-WT256-OURS\n").expect("dirty wt256 ours");

    let base_oid = hash_object_stdin(&linked_root, "s256-a\ns256-b\ns256-c\n");
    let ours_oid = hash_object_stdin(&linked_root, "s256-a-ours\ns256-b\ns256-c\n");
    let theirs_oid = hash_object_stdin(&linked_root, "s256-a\ns256-b\ns256-c-theirs\n");
    assert_eq!(base_oid.len(), 64, "expected 64-hex SHA-256 oid");
    assert_eq!(ours_oid.len(), 64, "expected 64-hex SHA-256 oid");
    assert_eq!(theirs_oid.len(), 64, "expected 64-hex SHA-256 oid");

    // Snapshot all four surfaces BEFORE running `merge-file --object-id -p` in `wt256`.
    let linked_index_path = linked_root.join(".libra/index");
    assert!(
        linked_index_path.is_file(),
        "expected per-worktree SHA-256 index at {}",
        linked_index_path.display()
    );
    let main_index_before = fs::read(main_root.join(".libra/index")).expect("read main index");
    let objects_before = snapshot_dir_files(&main_root.join(".libra/objects"));
    let linked_index_before = fs::read(&linked_index_path).expect("read wt256 index before");
    assert_ne!(
        linked_index_before, main_index_before,
        "SHA-256 linked worktree index must differ from main worktree index"
    );
    let refs_before = run_libra_command(&["show-ref"], &linked_root).stdout;
    let head_before = run_libra_command(&["rev-parse", "HEAD"], &linked_root).stdout;
    let worktree_before = snapshot_worktree_files(&linked_root);

    // AC1 & AC2: SHA-256 linked worktree `:path` reads wt256's own index and exits 0.
    let idx_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        &linked_root,
    );
    assert_eq!(
        idx_out.status.code(),
        Some(0),
        "AC2: SHA-256 linked worktree :path clean merge must exit 0, stderr={}",
        String::from_utf8_lossy(&idx_out.stderr)
    );
    assert_eq!(
        idx_out.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC1: SHA-256 linked worktree :path must read wt256's index, not main's"
    );

    // AC3 & AC4: SHA-256 linked worktree 64-hex OID clean merge matches Git and exits 0.
    let oid_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            &ours_oid,
            &base_oid,
            &theirs_oid,
        ],
        &linked_root,
    );
    assert_eq!(
        oid_out.status.code(),
        Some(0),
        "AC4: SHA-256 linked worktree OID clean merge must exit 0, stderr={}",
        String::from_utf8_lossy(&oid_out.stderr)
    );
    assert_eq!(
        oid_out.stdout, b"s256-a-ours\ns256-b\ns256-c-theirs\n",
        "AC3: SHA-256 linked worktree OID stdout must match Git"
    );

    // AC5-AC8: all four snapshots remain completely unchanged after `-p` runs.
    assert_eq!(
        objects_before,
        snapshot_dir_files(&main_root.join(".libra/objects")),
        "AC5: shared SHA-256 object store unchanged"
    );
    assert_eq!(
        linked_index_before,
        fs::read(&linked_index_path).expect("read wt256 index after"),
        "AC6: SHA-256 linked worktree index unchanged"
    );
    assert_eq!(
        refs_before,
        run_libra_command(&["show-ref"], &linked_root).stdout,
        "AC7: refs unchanged"
    );
    assert_eq!(
        head_before,
        run_libra_command(&["rev-parse", "HEAD"], &linked_root).stdout,
        "AC7: HEAD unchanged"
    );
    assert_eq!(
        worktree_before,
        snapshot_worktree_files(&linked_root),
        "AC8: SHA-256 linked worktree files unchanged"
    );
}

// ===========================================================================
// Issue #554 M554-09: `--object-id` clean blob persistence (without `-p`)
// ===========================================================================

#[test]
fn issue_554_object_write_clean() {
    // Two isolated repositories to verify blobs are persisted ONLY into the selected repo (AC4).
    let repo_a = tempfile::tempdir().expect("tempdir repo_a");
    let root_a = repo_a.path();
    assert_cli_success(&run_libra_command(&["init"], root_a), "init repo_a");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root_a),
        "config user.name a",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root_a),
        "config user.email a",
    );
    fs::write(root_a.join("orig.txt"), b"line1\nline2\nline3\n").expect("write orig.txt");
    fs::write(root_a.join("ours.txt"), b"line1-ours\nline2\nline3\n").expect("write ours.txt");
    fs::write(root_a.join("theirs.txt"), b"line1\nline2\nline3-theirs\n")
        .expect("write theirs.txt");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "ours.txt", "theirs.txt"], root_a),
        "add repo_a",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial a", "--no-verify"], root_a),
        "commit repo_a",
    );
    let head_commit_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root_a).stdout)
            .trim()
            .to_string();

    let repo_b = tempfile::tempdir().expect("tempdir repo_b");
    let root_b = repo_b.path();
    assert_cli_success(&run_libra_command(&["init"], root_b), "init repo_b");

    // Capture snapshots BEFORE running invalid-input probes and clean persistence.
    let repo_a_objects_before_invalid = snapshot_dir_files(&root_a.join(".libra/objects"));
    let repo_a_index_before = fs::read(root_a.join(".libra/index")).expect("read repo_a index");
    let repo_a_refs_before = run_libra_command(&["show-ref"], root_a).stdout;
    let repo_a_head_before = run_libra_command(&["rev-parse", "HEAD"], root_a).stdout;
    let repo_a_worktree_before = snapshot_worktree_files(root_a);
    let repo_b_objects_before = snapshot_dir_files(&root_b.join(".libra/objects"));

    // AC8: validation failures without `-p` (missing path, non-blob oid, invalid spec)
    // must fail before writing any result blob.
    for bad_args in [
        vec![
            "merge-file",
            "--object-id",
            ":missing.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        vec![
            "merge-file",
            "--object-id",
            head_commit_oid.as_str(),
            ":orig.txt",
            ":theirs.txt",
        ],
        vec![
            "merge-file",
            "--object-id",
            ":../escape.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
    ] {
        let out = run_libra_command(&bad_args, root_a);
        assert_eq!(out.status.code(), Some(128), "AC8 bad args {bad_args:?}");
        assert!(out.stdout.is_empty(), "AC8 stdout empty for {bad_args:?}");
    }
    assert_eq!(
        repo_a_objects_before_invalid,
        snapshot_dir_files(&root_a.join(".libra/objects")),
        "AC8: failed input validations must not write any blob into repo_a"
    );

    // AC1, AC2, AC3: clean merge without `-p` persists the result blob, outputs `<oid>\n`, exits 0.
    let write_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            ":ours.txt",
            ":orig.txt",
            ":theirs.txt",
        ],
        root_a,
    );
    assert_eq!(
        write_out.status.code(),
        Some(0),
        "AC3: clean persistence must exit 0, stderr={}",
        String::from_utf8_lossy(&write_out.stderr)
    );
    assert!(
        write_out.stderr.is_empty(),
        "AC3: clean persistence must keep stderr empty, got: {}",
        String::from_utf8_lossy(&write_out.stderr)
    );
    let stdout_text = stdout_str(&write_out);
    assert!(
        stdout_text.ends_with('\n'),
        "AC1: stdout must be `<oid>\\n`, got: {stdout_text:?}"
    );
    let result_oid = stdout_text.trim_end_matches('\n');
    // Matches Git's SHA-1 blob OID for `line1-ours\nline2\nline3-theirs\n`.
    assert_eq!(
        result_oid, "30df378a1263d357885769529df4c3b503b3bb5d",
        "AC1: clean persisted blob OID must match Git"
    );

    // AC2: reading back the persisted OID yields the exact merged bytes.
    let readback = run_libra_command(&["cat-file", "-p", result_oid], root_a);
    assert_cli_success(&readback, "cat-file -p persisted clean blob");
    assert_eq!(
        readback.stdout, b"line1-ours\nline2\nline3-theirs\n",
        "AC2: read-back blob bytes must match Git clean merge output"
    );

    // AC4: blob exists in repo_a, and isolated repo_b's object store is completely untouched.
    let exists_b = run_libra_command(&["cat-file", "-e", result_oid], root_b);
    assert_ne!(
        exists_b.status.code(),
        Some(0),
        "AC4: persisted blob must not appear in isolated repo_b"
    );
    assert_eq!(
        repo_b_objects_before,
        snapshot_dir_files(&root_b.join(".libra/objects")),
        "AC4: isolated repo_b object store must be completely unchanged"
    );

    // AC5, AC6, AC7: index, refs, HEAD, and worktree in repo_a remain unchanged.
    assert_eq!(
        repo_a_index_before,
        fs::read(root_a.join(".libra/index")).expect("read repo_a index after"),
        "AC5: index unchanged after clean blob persistence"
    );
    assert_eq!(
        repo_a_refs_before,
        run_libra_command(&["show-ref"], root_a).stdout,
        "AC6: refs unchanged after clean blob persistence"
    );
    assert_eq!(
        repo_a_head_before,
        run_libra_command(&["rev-parse", "HEAD"], root_a).stdout,
        "AC6: HEAD unchanged after clean blob persistence"
    );
    assert_eq!(
        repo_a_worktree_before,
        snapshot_worktree_files(root_a),
        "AC7: worktree unchanged after clean blob persistence"
    );

    // Also verify SHA-256 clean persistence writes a 64-hex blob and reads back cleanly.
    let repo_256 = tempfile::tempdir().expect("tempdir sha256 write clean");
    let root_256 = repo_256.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256"], root_256),
        "init sha256 repo",
    );
    let b256 = hash_object_stdin(root_256, "line1\nline2\nline3\n");
    let o256 = hash_object_stdin(root_256, "line1-ours\nline2\nline3\n");
    let t256 = hash_object_stdin(root_256, "line1\nline2\nline3-theirs\n");
    let w256 = run_libra_command(
        &["merge-file", "--object-id", &o256, &b256, &t256],
        root_256,
    );
    assert_eq!(w256.status.code(), Some(0));
    let oid256 = stdout_str(&w256).trim().to_string();
    assert_eq!(oid256.len(), 64, "expected 64-hex SHA-256 persisted oid");
    let rb256 = run_libra_command(&["cat-file", "-p", &oid256], root_256);
    assert_cli_success(&rb256, "cat-file -p sha256 persisted clean blob");
    assert_eq!(rb256.stdout, b"line1-ours\nline2\nline3-theirs\n");
}

// ===========================================================================
// Shared helpers for Issue #554 M554-14/20/15/21/10/22/24/11/23/25
// ===========================================================================

const TC3141_EXPECTED_CONFLICT: &str = "\
line1
<<<<<<< :new2.txt
ours
=======
theirs
>>>>>>> :new3.txt
line3
";
const TC3141_SHA1_OID: &str = "4790a22495bb32a144642b2a338dbb7f1811778b";
const TC3141_SHA256_OID: &str = "8798899334ec0cb579223a6ff3b1627f1a6d9e34a7c549c5fbfcf4216b13b7f5";

const TC3142_EXPECTED_CONFLICT: &str = "\
line1
<<<<<<< label1
ours
=======
theirs
>>>>>>> label3
line3
";
const TC3142_SHA1_OID: &str = "faa65a2c2d24c3cb9f2d279d91effd499602b2e2";
const TC3142_SHA256_OID: &str = "0f2d8c8454d5696ad14f3efcd540be171518456b3c4a01e91aa10c873ff37738";

const TC3142_EXPECTED_DIFF3_CONFLICT: &str = "\
line1
<<<<<<< label1
ours
||||||| label2
orig
=======
theirs
>>>>>>> label3
line3
";
const TC3142_DIFF3_SHA1_OID: &str = "249728713122c8fed2a8cd912e5c941b555a28e4";

const CLEAN_EXPECTED_TEXT: &str = "line1-ours\nline2\nline3-theirs\n";
const CLEAN_SHA1_OID: &str = "30df378a1263d357885769529df4c3b503b3bb5d";

/// Initialize a committed repository (SHA-1 or SHA-256) with staged clean inputs
/// (`clean_orig.txt`, `clean_ours.txt`, `clean_theirs.txt`) and TC-3141/3142
/// conflict inputs (`orig.txt`, `new2.txt`, `new3.txt`), then dirty worktree
/// copies to prove `--object-id` reads index blobs rather than disk files.
fn init_object_merge_fixture_repo(sha256: bool) -> TempDir {
    let repo = tempfile::tempdir().expect("tempdir object merge fixture");
    let root = repo.path();
    let init_args: &[&str] = if sha256 {
        &["init", "--object-format=sha256"]
    } else {
        &["init"]
    };
    assert_cli_success(&run_libra_command(init_args, root), "init fixture repo");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], root),
        "config user.email",
    );

    fs::write(root.join("clean_orig.txt"), b"line1\nline2\nline3\n").expect("write clean_orig");
    fs::write(root.join("clean_ours.txt"), b"line1-ours\nline2\nline3\n")
        .expect("write clean_ours");
    fs::write(
        root.join("clean_theirs.txt"),
        b"line1\nline2\nline3-theirs\n",
    )
    .expect("write clean_theirs");

    fs::write(root.join("orig.txt"), b"line1\norig\nline3\n").expect("write orig.txt");
    fs::write(root.join("new2.txt"), b"line1\nours\nline3\n").expect("write new2.txt");
    fs::write(root.join("new3.txt"), b"line1\ntheirs\nline3\n").expect("write new3.txt");

    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "clean_orig.txt",
                "clean_ours.txt",
                "clean_theirs.txt",
                "orig.txt",
                "new2.txt",
                "new3.txt",
            ],
            root,
        ),
        "stage fixture files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fixture commit", "--no-verify"], root),
        "commit fixture files",
    );

    // Dirty working-tree copies without re-staging.
    fs::write(root.join("clean_ours.txt"), b"DIRTY-CLEAN-OURS\n").expect("dirty clean_ours");
    fs::write(root.join("new2.txt"), b"DIRTY-CONFLICT-OURS\n").expect("dirty new2");
    repo
}

/// Strictly parse `--machine` NDJSON stdout: must end with `\n`, contain
/// exactly one JSON line (proving zero raw merged text or bare OID leakage),
/// and carry a valid `merge-file` envelope object.
fn parse_ndjson_single_line(output: &Output, label: &str) -> serde_json::Value {
    let stdout = stdout_str(output);
    assert!(
        stdout.ends_with('\n'),
        "{label}: NDJSON stdout must end with newline, got: {stdout:?}"
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "{label}: NDJSON stdout must be exactly 1 line (no raw text or bare OID mixed in), got: {stdout:?}"
    );
    let parsed: serde_json::Value = serde_json::from_str(lines[0]).unwrap_or_else(|err| {
        panic!(
            "{label}: NDJSON line must be valid JSON ({err}): {:?}",
            lines[0]
        )
    });
    assert!(
        parsed.is_object(),
        "{label}: NDJSON payload must be a JSON object: {parsed}"
    );
    assert_eq!(parsed["ok"], serde_json::json!(true), "{label}: ok");
    assert_eq!(
        parsed["command"],
        serde_json::json!("merge-file"),
        "{label}: command"
    );
    parsed
}

// ===========================================================================
// Issue #554 M554-14: `--object-id -p` `--json` output (clean & conflict)
// ===========================================================================

#[test]
fn issue_554_object_json() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let repo = init_object_merge_fixture_repo(sha256);
        let root = repo.path();

        // Snapshot all four surfaces before read-only `-p` JSON operations.
        let objects_before = snapshot_dir_files(&root.join(".libra/objects"));
        let index_before = fs::read(root.join(".libra/index")).expect("read index before");
        let refs_before = run_libra_command(&["show-ref"], root).stdout;
        let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
        let worktree_before = snapshot_worktree_files(root);

        // AC1..AC4: clean `-p` JSON output -> merged text, conflict=false, written=false, exit 0.
        let clean = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                "-p",
                ":clean_ours.txt",
                ":clean_orig.txt",
                ":clean_theirs.txt",
            ],
            root,
        );
        assert_eq!(
            clean.status.code(),
            Some(0),
            "{fmt_tag} AC4: clean -p --json must exit 0, stderr={}",
            String::from_utf8_lossy(&clean.stderr)
        );
        assert!(
            clean.stderr.is_empty(),
            "{fmt_tag} AC4: clean -p --json stderr must be empty"
        );
        let clean_json = parse_json_stdout(&clean);
        assert_eq!(clean_json["ok"], serde_json::json!(true));
        assert_eq!(clean_json["command"], serde_json::json!("merge-file"));
        assert_eq!(
            clean_json["data"]["merged"].as_str(),
            Some(CLEAN_EXPECTED_TEXT),
            "{fmt_tag} AC1: clean -p JSON merged must equal expected text"
        );
        assert_eq!(
            clean_json["data"]["conflict"].as_bool(),
            Some(false),
            "{fmt_tag} AC2: clean -p JSON conflict must be false"
        );
        assert_eq!(
            clean_json["data"]["written"].as_bool(),
            Some(false),
            "{fmt_tag} AC3: clean -p JSON written must be false"
        );
        assert!(
            clean_json["data"].get("oid").is_none(),
            "{fmt_tag}: -p JSON must omit oid"
        );

        // AC5..AC8: conflict `-p` JSON output -> merged conflict text, conflict=true, written=false, exit 1.
        let conflict = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                "-p",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root,
        );
        assert_eq!(
            conflict.status.code(),
            Some(1),
            "{fmt_tag} AC8: conflict -p --json must exit 1, stderr={}",
            String::from_utf8_lossy(&conflict.stderr)
        );
        assert!(
            conflict.stderr.is_empty(),
            "{fmt_tag} AC8: conflict -p --json stderr must be empty"
        );
        let conflict_json = parse_json_stdout(&conflict);
        assert_eq!(conflict_json["ok"], serde_json::json!(true));
        assert_eq!(conflict_json["command"], serde_json::json!("merge-file"));
        assert_eq!(
            conflict_json["data"]["merged"].as_str(),
            Some(TC3141_EXPECTED_CONFLICT),
            "{fmt_tag} AC5: conflict -p JSON merged must equal expected conflict text"
        );
        assert_eq!(
            conflict_json["data"]["conflict"].as_bool(),
            Some(true),
            "{fmt_tag} AC6: conflict -p JSON conflict must be true"
        );
        assert_eq!(
            conflict_json["data"]["written"].as_bool(),
            Some(false),
            "{fmt_tag} AC7: conflict -p JSON written must be false"
        );
        assert!(
            conflict_json["data"].get("oid").is_none(),
            "{fmt_tag}: -p JSON must omit oid on conflict"
        );

        // Read-only invariant: all four snapshots remain untouched.
        assert_eq!(
            objects_before,
            snapshot_dir_files(&root.join(".libra/objects")),
            "{fmt_tag}: object store unchanged for -p --json"
        );
        assert_eq!(
            index_before,
            fs::read(root.join(".libra/index")).expect("read index after"),
            "{fmt_tag}: index unchanged for -p --json"
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root).stdout,
            "{fmt_tag}: refs unchanged for -p --json"
        );
        assert_eq!(
            head_before,
            run_libra_command(&["rev-parse", "HEAD"], root).stdout,
            "{fmt_tag}: HEAD unchanged for -p --json"
        );
        assert_eq!(
            worktree_before,
            snapshot_worktree_files(root),
            "{fmt_tag}: worktree unchanged for -p --json"
        );
    }
}

// ===========================================================================
// Issue #554 M554-20: clean non-`-p` `--object-id` `--json` output
// ===========================================================================

#[test]
fn issue_554_object_json_write() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_len = if sha256 { 64 } else { 40 };
        let repo = init_object_merge_fixture_repo(sha256);
        let root = repo.path();

        let index_before = fs::read(root.join(".libra/index")).expect("read index before");
        let refs_before = run_libra_command(&["show-ref"], root).stdout;
        let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
        let worktree_before = snapshot_worktree_files(root);

        // AC1..AC6: clean non-`-p` --json persists blob, returns oid/conflict=false/written=true,
        // omits merged, reads back expected bytes, exits 0, zero bare OID mixed into stdout.
        let out = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                ":clean_ours.txt",
                ":clean_orig.txt",
                ":clean_theirs.txt",
            ],
            root,
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "{fmt_tag} AC6: clean non-p --json must exit 0, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{fmt_tag}: clean non-p --json stderr must be empty"
        );
        let json = parse_json_stdout(&out);
        assert_eq!(json["ok"], serde_json::json!(true));
        assert_eq!(json["command"], serde_json::json!("merge-file"));
        let oid = json["data"]["oid"]
            .as_str()
            .expect("AC1: clean non-p --json must include data.oid");
        assert_eq!(oid.len(), expected_len, "{fmt_tag} AC1: expected hash len");
        if !sha256 {
            assert_eq!(
                oid, CLEAN_SHA1_OID,
                "AC1: SHA-1 clean persisted oid must match Git"
            );
        }
        assert_eq!(
            json["data"]["conflict"].as_bool(),
            Some(false),
            "{fmt_tag} AC2: conflict must be false"
        );
        assert_eq!(
            json["data"]["written"].as_bool(),
            Some(true),
            "{fmt_tag} AC3: written must be true"
        );
        assert!(
            json["data"].get("merged").is_none(),
            "{fmt_tag} AC4: clean non-p --json must omit merged"
        );

        // AC5: reading back the returned OID produces the exact clean merged bytes.
        let readback = run_libra_command(&["cat-file", "-p", oid], root);
        assert_cli_success(&readback, "cat-file -p persisted clean json blob");
        assert_eq!(
            readback.stdout,
            CLEAN_EXPECTED_TEXT.as_bytes(),
            "{fmt_tag} AC5: readback blob must match expected clean text"
        );

        // Index, refs, HEAD, and worktree must remain untouched.
        assert_eq!(
            index_before,
            fs::read(root.join(".libra/index")).expect("read index after"),
            "{fmt_tag}: index unchanged"
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root).stdout,
            "{fmt_tag}: refs unchanged"
        );
        assert_eq!(
            head_before,
            run_libra_command(&["rev-parse", "HEAD"], root).stdout,
            "{fmt_tag}: HEAD unchanged"
        );
        assert_eq!(
            worktree_before,
            snapshot_worktree_files(root),
            "{fmt_tag}: worktree unchanged"
        );
    }

    // Linked worktree parity for clean non-`-p` --json persistence.
    let base_dir = tempfile::tempdir().expect("tempdir linked json write");
    let main_root = base_dir.path().join("main");
    let linked_root = base_dir.path().join("wt_json");
    fs::create_dir_all(&main_root).expect("create main_root");
    assert_cli_success(&run_libra_command(&["init"], &main_root), "init main");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], &main_root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], &main_root),
        "config user.email",
    );
    fs::write(main_root.join("clean_orig.txt"), b"line1\nline2\nline3\n").expect("write orig");
    fs::write(
        main_root.join("clean_ours.txt"),
        b"line1-ours\nline2\nline3\n",
    )
    .expect("write ours");
    fs::write(
        main_root.join("clean_theirs.txt"),
        b"line1\nline2\nline3-theirs\n",
    )
    .expect("write theirs");
    assert_cli_success(
        &run_libra_command(
            &[
                "add",
                "clean_orig.txt",
                "clean_ours.txt",
                "clean_theirs.txt",
            ],
            &main_root,
        ),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &main_root),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt_json",
                "--path",
                linked_root.to_str().expect("utf8 path"),
            ],
            &main_root,
        ),
        "worktree add",
    );
    let wt_index_before = fs::read(linked_root.join(".libra/index")).expect("wt index before");
    let wt_out = run_libra_command(
        &[
            "--json",
            "merge-file",
            "--object-id",
            ":clean_ours.txt",
            ":clean_orig.txt",
            ":clean_theirs.txt",
        ],
        &linked_root,
    );
    assert_eq!(wt_out.status.code(), Some(0));
    let wt_json = parse_json_stdout(&wt_out);
    assert_eq!(wt_json["data"]["oid"].as_str(), Some(CLEAN_SHA1_OID));
    assert_eq!(wt_json["data"]["conflict"].as_bool(), Some(false));
    assert_eq!(wt_json["data"]["written"].as_bool(), Some(true));
    assert!(wt_json["data"].get("merged").is_none());
    let wt_rb = run_libra_command(&["cat-file", "-p", CLEAN_SHA1_OID], &linked_root);
    assert_cli_success(&wt_rb, "cat-file in linked worktree");
    assert_eq!(wt_rb.stdout, CLEAN_EXPECTED_TEXT.as_bytes());
    assert_eq!(
        wt_index_before,
        fs::read(linked_root.join(".libra/index")).expect("wt index after")
    );
}

// ===========================================================================
// Issue #554 M554-15: `--object-id -p` `--machine` NDJSON output
// ===========================================================================

#[test]
fn issue_554_object_machine() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let repo = init_object_merge_fixture_repo(sha256);
        let root = repo.path();

        let objects_before = snapshot_dir_files(&root.join(".libra/objects"));
        let index_before = fs::read(root.join(".libra/index")).expect("read index before");
        let refs_before = run_libra_command(&["show-ref"], root).stdout;
        let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
        let worktree_before = snapshot_worktree_files(root);

        // AC1, AC3, AC4, AC5: clean `-p` machine matches JSON data, single-line NDJSON,
        // no raw text leakage, exit 0.
        let clean_json_out = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                "-p",
                ":clean_ours.txt",
                ":clean_orig.txt",
                ":clean_theirs.txt",
            ],
            root,
        );
        assert_eq!(clean_json_out.status.code(), Some(0));
        let clean_json = parse_json_stdout(&clean_json_out);

        let clean_machine_out = run_libra_command(
            &[
                "--machine",
                "merge-file",
                "--object-id",
                "-p",
                ":clean_ours.txt",
                ":clean_orig.txt",
                ":clean_theirs.txt",
            ],
            root,
        );
        assert_eq!(
            clean_machine_out.status.code(),
            Some(0),
            "{fmt_tag} AC5: clean -p --machine must exit 0, stderr={}",
            String::from_utf8_lossy(&clean_machine_out.stderr)
        );
        assert!(
            clean_machine_out.stderr.is_empty(),
            "{fmt_tag}: clean -p --machine stderr must be empty"
        );
        let clean_machine = parse_ndjson_single_line(&clean_machine_out, "M554-15 clean -p");
        assert_eq!(
            clean_machine["data"], clean_json["data"],
            "{fmt_tag} AC1: clean -p machine data must match JSON"
        );
        assert_eq!(
            clean_machine["data"]["merged"].as_str(),
            Some(CLEAN_EXPECTED_TEXT)
        );
        assert_eq!(clean_machine["data"]["conflict"].as_bool(), Some(false));
        assert_eq!(clean_machine["data"]["written"].as_bool(), Some(false));
        assert!(clean_machine["data"].get("oid").is_none());

        // AC2, AC3, AC4, AC6: conflict `-p` machine matches JSON data, single-line NDJSON,
        // no raw markers leaked, exit 1.
        let conflict_json_out = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                "-p",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root,
        );
        assert_eq!(conflict_json_out.status.code(), Some(1));
        let conflict_json = parse_json_stdout(&conflict_json_out);

        let conflict_machine_out = run_libra_command(
            &[
                "--machine",
                "merge-file",
                "--object-id",
                "-p",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root,
        );
        assert_eq!(
            conflict_machine_out.status.code(),
            Some(1),
            "{fmt_tag} AC6: conflict -p --machine must exit 1, stderr={}",
            String::from_utf8_lossy(&conflict_machine_out.stderr)
        );
        assert!(
            conflict_machine_out.stderr.is_empty(),
            "{fmt_tag}: conflict -p --machine stderr must be empty"
        );
        let conflict_machine =
            parse_ndjson_single_line(&conflict_machine_out, "M554-15 conflict -p");
        assert_eq!(
            conflict_machine["data"], conflict_json["data"],
            "{fmt_tag} AC2: conflict -p machine data must match JSON"
        );
        assert_eq!(
            conflict_machine["data"]["merged"].as_str(),
            Some(TC3141_EXPECTED_CONFLICT)
        );
        assert_eq!(conflict_machine["data"]["conflict"].as_bool(), Some(true));
        assert_eq!(conflict_machine["data"]["written"].as_bool(), Some(false));
        assert!(conflict_machine["data"].get("oid").is_none());

        // Read-only invariant: all four snapshots remain untouched.
        assert_eq!(
            objects_before,
            snapshot_dir_files(&root.join(".libra/objects")),
            "{fmt_tag}: object store unchanged for -p --machine"
        );
        assert_eq!(
            index_before,
            fs::read(root.join(".libra/index")).expect("read index after"),
            "{fmt_tag}: index unchanged for -p --machine"
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root).stdout,
            "{fmt_tag}: refs unchanged for -p --machine"
        );
        assert_eq!(
            head_before,
            run_libra_command(&["rev-parse", "HEAD"], root).stdout,
            "{fmt_tag}: HEAD unchanged for -p --machine"
        );
        assert_eq!(
            worktree_before,
            snapshot_worktree_files(root),
            "{fmt_tag}: worktree unchanged for -p --machine"
        );
    }
}

// ===========================================================================
// Issue #554 M554-21: clean non-`-p` `--object-id` `--machine` NDJSON output
// ===========================================================================

#[test]
fn issue_554_object_machine_write() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_len = if sha256 { 64 } else { 40 };
        let repo = init_object_merge_fixture_repo(sha256);
        let root = repo.path();

        let index_before = fs::read(root.join(".libra/index")).expect("read index before");
        let refs_before = run_libra_command(&["show-ref"], root).stdout;
        let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
        let worktree_before = snapshot_worktree_files(root);

        // AC1..AC8: clean non-`-p` --machine returns oid, conflict=false, written=true,
        // omits merged, single-line NDJSON with no bare OID mixed in, reads back expected
        // blob, exits 0.
        let out = run_libra_command(
            &[
                "--machine",
                "merge-file",
                "--object-id",
                ":clean_ours.txt",
                ":clean_orig.txt",
                ":clean_theirs.txt",
            ],
            root,
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "{fmt_tag} AC8: clean non-p --machine must exit 0, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{fmt_tag}: clean non-p --machine stderr must be empty"
        );
        let ndjson = parse_ndjson_single_line(&out, "M554-21 clean non-p");
        let oid = ndjson["data"]["oid"]
            .as_str()
            .expect("AC1: clean non-p --machine must include data.oid");
        assert_eq!(oid.len(), expected_len, "{fmt_tag} AC1: expected hash len");
        if !sha256 {
            assert_eq!(
                oid, CLEAN_SHA1_OID,
                "AC1: SHA-1 clean persisted oid must match Git"
            );
        }
        assert_eq!(
            ndjson["data"]["conflict"].as_bool(),
            Some(false),
            "{fmt_tag} AC2: conflict must be false"
        );
        assert_eq!(
            ndjson["data"]["written"].as_bool(),
            Some(true),
            "{fmt_tag} AC3: written must be true"
        );
        assert!(
            ndjson["data"].get("merged").is_none(),
            "{fmt_tag} AC4: clean non-p --machine must omit merged"
        );

        // AC7: reading back the machine-returned OID yields exact expected blob bytes.
        let readback = run_libra_command(&["cat-file", "-p", oid], root);
        assert_cli_success(&readback, "cat-file -p persisted clean machine blob");
        assert_eq!(
            readback.stdout,
            CLEAN_EXPECTED_TEXT.as_bytes(),
            "{fmt_tag} AC7: readback blob must match expected clean text"
        );

        assert_eq!(
            index_before,
            fs::read(root.join(".libra/index")).expect("read index after"),
            "{fmt_tag}: index unchanged"
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root).stdout,
            "{fmt_tag}: refs unchanged"
        );
        assert_eq!(
            head_before,
            run_libra_command(&["rev-parse", "HEAD"], root).stdout,
            "{fmt_tag}: HEAD unchanged"
        );
        assert_eq!(
            worktree_before,
            snapshot_worktree_files(root),
            "{fmt_tag}: worktree unchanged"
        );
    }
}

// ===========================================================================
// Issue #554 M554-10: default-label conflict non-`-p` persistence (TC-3141)
// ===========================================================================

#[test]
fn issue_554_object_write_conflict() {
    // SHA-1 + isolated repo B + SHA-256 parity.
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_oid = if sha256 {
            TC3141_SHA256_OID
        } else {
            TC3141_SHA1_OID
        };
        let repo_a = init_object_merge_fixture_repo(sha256);
        let root_a = repo_a.path();

        let repo_b = tempfile::tempdir().expect("tempdir isolated repo_b");
        let root_b = repo_b.path();
        let init_b: &[&str] = if sha256 {
            &["init", "--object-format=sha256"]
        } else {
            &["init"]
        };
        assert_cli_success(&run_libra_command(init_b, root_b), "init repo_b");
        let repo_b_objects_before = snapshot_dir_files(&root_b.join(".libra/objects"));

        let index_before = fs::read(root_a.join(".libra/index")).expect("read index before");
        let refs_before = run_libra_command(&["show-ref"], root_a).stdout;
        let head_before = run_libra_command(&["rev-parse", "HEAD"], root_a).stdout;
        let worktree_before = snapshot_worktree_files(root_a);

        // AC1, AC2, AC3: TC-3141 default-label conflict persists blob, prints `<oid>\n`, exits 1.
        let out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root_a,
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "{fmt_tag} AC3: TC-3141 conflict persistence must exit 1, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{fmt_tag} AC3: TC-3141 conflict persistence stderr must stay silent, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout_text = stdout_str(&out);
        assert_eq!(
            stdout_text,
            format!("{expected_oid}\n"),
            "{fmt_tag} AC1: TC-3141 persisted OID must match real Git"
        );
        let result_oid = stdout_text.trim_end_matches('\n');

        // AC2: reading back the persisted blob via `cat-file blob` matches real Git byte-for-byte.
        let readback = run_libra_command(&["cat-file", "blob", result_oid], root_a);
        assert_cli_success(&readback, "cat-file blob TC-3141 conflict result");
        assert_eq!(
            readback.stdout,
            TC3141_EXPECTED_CONFLICT.as_bytes(),
            "{fmt_tag} AC2: TC-3141 readback blob must match Git byte-for-byte"
        );

        // Isolated repo_b remains untouched.
        assert_eq!(
            repo_b_objects_before,
            snapshot_dir_files(&root_b.join(".libra/objects")),
            "{fmt_tag}: isolated repo_b object store must be untouched"
        );
        assert_ne!(
            run_libra_command(&["cat-file", "-e", result_oid], root_b)
                .status
                .code(),
            Some(0),
            "{fmt_tag}: persisted conflict blob must not leak into repo_b"
        );

        // AC4, AC5, AC6: index, refs, HEAD, and worktree snapshots remain unchanged.
        assert_eq!(
            index_before,
            fs::read(root_a.join(".libra/index")).expect("read index after"),
            "{fmt_tag} AC4: index unchanged"
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root_a).stdout,
            "{fmt_tag} AC5: refs unchanged"
        );
        assert_eq!(
            head_before,
            run_libra_command(&["rev-parse", "HEAD"], root_a).stdout,
            "{fmt_tag} AC5: HEAD unchanged"
        );
        assert_eq!(
            worktree_before,
            snapshot_worktree_files(root_a),
            "{fmt_tag} AC6: worktree unchanged"
        );
    }

    // Linked worktree parity (SHA-1): conflict persistence writes to shared objects
    // without touching linked worktree index, refs, or working tree files.
    let base_dir = tempfile::tempdir().expect("tempdir linked conflict write");
    let main_root = base_dir.path().join("main");
    let linked_root = base_dir.path().join("wt_conflict");
    fs::create_dir_all(&main_root).expect("create main_root");
    assert_cli_success(&run_libra_command(&["init"], &main_root), "init main");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], &main_root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], &main_root),
        "config user.email",
    );
    fs::write(main_root.join("orig.txt"), b"line1\norig\nline3\n").expect("write orig");
    fs::write(main_root.join("new2.txt"), b"line1\nours\nline3\n").expect("write new2");
    fs::write(main_root.join("new3.txt"), b"line1\ntheirs\nline3\n").expect("write new3");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "new2.txt", "new3.txt"], &main_root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &main_root),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt_conflict",
                "--path",
                linked_root.to_str().expect("utf8 path"),
            ],
            &main_root,
        ),
        "worktree add",
    );
    let wt_index_before = fs::read(linked_root.join(".libra/index")).expect("wt index before");
    let wt_worktree_before = snapshot_worktree_files(&linked_root);
    let wt_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            ":new2.txt",
            ":orig.txt",
            ":new3.txt",
        ],
        &linked_root,
    );
    assert_eq!(wt_out.status.code(), Some(1));
    assert!(wt_out.stderr.is_empty());
    assert_eq!(stdout_str(&wt_out), format!("{TC3141_SHA1_OID}\n"));
    let wt_rb = run_libra_command(&["cat-file", "blob", TC3141_SHA1_OID], &linked_root);
    assert_cli_success(&wt_rb, "cat-file blob in linked worktree");
    assert_eq!(wt_rb.stdout, TC3141_EXPECTED_CONFLICT.as_bytes());
    assert_eq!(
        wt_index_before,
        fs::read(linked_root.join(".libra/index")).expect("wt index after")
    );
    assert_eq!(wt_worktree_before, snapshot_worktree_files(&linked_root));

    // Forward-only recovery contract: if stdout fails AFTER `storage.put` persists the
    // conflict blob, the persisted blob MUST remain in the object store (never auto-deleted).
    {
        let fault_repo = init_object_merge_fixture_repo(false);
        let fault_root = fault_repo.path();
        assert_ne!(
            run_libra_command(&["cat-file", "-e", TC3141_SHA1_OID], fault_root)
                .status
                .code(),
            Some(0),
            "conflict blob must not pre-exist before fault test"
        );
        let (pipe_reader, pipe_writer) = std::io::pipe().expect("create stdout fault pipe");
        drop(pipe_reader);
        let mut cmd = super::base_libra_command(
            &[
                "merge-file",
                "--object-id",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            fault_root,
        );
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::from(pipe_writer));
        cmd.stderr(std::process::Stdio::piped());
        let fault_out = cmd
            .spawn()
            .expect("spawn with broken stdout pipe")
            .wait_with_output()
            .expect("wait with broken stdout pipe");
        assert_eq!(
            fault_out.status.code(),
            Some(128),
            "stdout write failure after blob put must exit 128, stderr={}",
            String::from_utf8_lossy(&fault_out.stderr)
        );
        let readback_after_fault =
            run_libra_command(&["cat-file", "blob", TC3141_SHA1_OID], fault_root);
        assert_cli_success(
            &readback_after_fault,
            "persisted conflict blob must survive stdout write failure without auto-deletion",
        );
        assert_eq!(
            readback_after_fault.stdout,
            TC3141_EXPECTED_CONFLICT.as_bytes()
        );
    }
}

// ===========================================================================
// Issue #554 M554-22: default-label conflict non-`-p` `--json` output
// ===========================================================================

#[test]
fn issue_554_object_write_conflict_structured() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_oid = if sha256 {
            TC3141_SHA256_OID
        } else {
            TC3141_SHA1_OID
        };

        // Human run on repo_human to get reference OID.
        let repo_human = init_object_merge_fixture_repo(sha256);
        let human_out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            repo_human.path(),
        );
        assert_eq!(human_out.status.code(), Some(1));
        let human_oid = stdout_str(&human_out).trim().to_string();
        assert_eq!(human_oid, expected_oid);

        // Fresh repo for `--json` so `--json` itself performs the blob persistence.
        let repo_json = init_object_merge_fixture_repo(sha256);
        let root_json = repo_json.path();
        let index_before = fs::read(root_json.join(".libra/index")).expect("index before");
        let refs_before = run_libra_command(&["show-ref"], root_json).stdout;
        let worktree_before = snapshot_worktree_files(root_json);

        // AC1..AC5: --json returns oid matching human oid, conflict=true, written=true, exit 1.
        let json_out = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root_json,
        );
        assert_eq!(
            json_out.status.code(),
            Some(1),
            "{fmt_tag} AC5: default-label conflict --json must exit 1, stderr={}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        assert!(
            json_out.stderr.is_empty(),
            "{fmt_tag}: conflict --json stderr must stay empty"
        );
        let parsed = parse_json_stdout(&json_out);
        assert_eq!(parsed["ok"], serde_json::json!(true));
        assert_eq!(parsed["command"], serde_json::json!("merge-file"));
        let oid = parsed["data"]["oid"]
            .as_str()
            .expect("AC1: --json must return data.oid");
        assert_eq!(
            oid, human_oid,
            "{fmt_tag} AC2: --json oid must match human oid"
        );
        assert_eq!(
            parsed["data"]["conflict"].as_bool(),
            Some(true),
            "{fmt_tag} AC3: conflict must be true"
        );
        assert_eq!(
            parsed["data"]["written"].as_bool(),
            Some(true),
            "{fmt_tag} AC4: written must be true"
        );
        assert!(
            parsed["data"].get("merged").is_none(),
            "{fmt_tag}: non-p conflict --json must omit merged"
        );

        let rb = run_libra_command(&["cat-file", "blob", oid], root_json);
        assert_cli_success(&rb, "cat-file blob from --json conflict oid");
        assert_eq!(rb.stdout, TC3141_EXPECTED_CONFLICT.as_bytes());
        assert_eq!(
            index_before,
            fs::read(root_json.join(".libra/index")).expect("index after")
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root_json).stdout
        );
        assert_eq!(worktree_before, snapshot_worktree_files(root_json));
    }
}

// ===========================================================================
// Issue #554 M554-24: default-label conflict non-`-p` `--machine` output
// ===========================================================================

#[test]
fn issue_554_object_write_conflict_machine() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_oid = if sha256 {
            TC3141_SHA256_OID
        } else {
            TC3141_SHA1_OID
        };

        let repo_human = init_object_merge_fixture_repo(sha256);
        let human_out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            repo_human.path(),
        );
        assert_eq!(human_out.status.code(), Some(1));
        let human_oid = stdout_str(&human_out).trim().to_string();
        assert_eq!(human_oid, expected_oid);

        let repo_machine = init_object_merge_fixture_repo(sha256);
        let root_machine = repo_machine.path();
        let index_before = fs::read(root_machine.join(".libra/index")).expect("index before");

        // AC1..AC7: --machine returns oid matching human oid, conflict=true, written=true,
        // single-line parseable NDJSON with no bare oid mixed in, exit 1.
        let machine_out = run_libra_command(
            &[
                "--machine",
                "merge-file",
                "--object-id",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root_machine,
        );
        assert_eq!(
            machine_out.status.code(),
            Some(1),
            "{fmt_tag} AC7: default-label conflict --machine must exit 1, stderr={}",
            String::from_utf8_lossy(&machine_out.stderr)
        );
        assert!(
            machine_out.stderr.is_empty(),
            "{fmt_tag}: conflict --machine stderr must stay empty"
        );
        let ndjson = parse_ndjson_single_line(&machine_out, "M554-24 default conflict");
        let oid = ndjson["data"]["oid"]
            .as_str()
            .expect("AC1: --machine must return data.oid");
        assert_eq!(
            oid, human_oid,
            "{fmt_tag} AC2: --machine oid must match human oid"
        );
        assert_eq!(
            ndjson["data"]["conflict"].as_bool(),
            Some(true),
            "{fmt_tag} AC3: conflict must be true"
        );
        assert_eq!(
            ndjson["data"]["written"].as_bool(),
            Some(true),
            "{fmt_tag} AC4: written must be true"
        );
        assert!(
            ndjson["data"].get("merged").is_none(),
            "{fmt_tag}: non-p conflict --machine must omit merged"
        );

        let rb = run_libra_command(&["cat-file", "blob", oid], root_machine);
        assert_cli_success(&rb, "cat-file blob from --machine conflict oid");
        assert_eq!(rb.stdout, TC3141_EXPECTED_CONFLICT.as_bytes());
        assert_eq!(
            index_before,
            fs::read(root_machine.join(".libra/index")).expect("index after")
        );
    }
}

// ===========================================================================
// Issue #554 M554-11: custom `-L` label conflict non-`-p` persistence (TC-3142)
// ===========================================================================

#[test]
fn issue_554_object_write_labels() {
    // SHA-1 + SHA-256 parity.
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_oid = if sha256 {
            TC3142_SHA256_OID
        } else {
            TC3142_SHA1_OID
        };
        let repo = init_object_merge_fixture_repo(sha256);
        let root = repo.path();

        let index_before = fs::read(root.join(".libra/index")).expect("read index before");
        let refs_before = run_libra_command(&["show-ref"], root).stdout;
        let head_before = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
        let worktree_before = snapshot_worktree_files(root);

        // AC1, AC2, AC3: TC-3142 custom `-L` labels persist conflict blob, print `<oid>\n`, exit 1.
        let out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                "-L",
                "label1",
                "-L",
                "label2",
                "-L",
                "label3",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root,
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "{fmt_tag} AC3: TC-3142 conflict persistence must exit 1, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stderr.is_empty(),
            "{fmt_tag} AC3: TC-3142 stderr must stay silent"
        );
        let stdout_text = stdout_str(&out);
        assert_eq!(
            stdout_text,
            format!("{expected_oid}\n"),
            "{fmt_tag} AC1: TC-3142 persisted OID must match real Git"
        );
        let result_oid = stdout_text.trim_end_matches('\n');

        let readback = run_libra_command(&["cat-file", "blob", result_oid], root);
        assert_cli_success(&readback, "cat-file blob TC-3142 conflict result");
        assert_eq!(
            readback.stdout,
            TC3142_EXPECTED_CONFLICT.as_bytes(),
            "{fmt_tag} AC2: TC-3142 readback blob must match real Git byte-for-byte"
        );

        // Also verify `--diff3` with all three `-L` labels persists the base label (`label2`).
        if !sha256 {
            let diff3_out = run_libra_command(
                &[
                    "merge-file",
                    "--object-id",
                    "--diff3",
                    "-L",
                    "label1",
                    "-L",
                    "label2",
                    "-L",
                    "label3",
                    ":new2.txt",
                    ":orig.txt",
                    ":new3.txt",
                ],
                root,
            );
            assert_eq!(diff3_out.status.code(), Some(1));
            assert!(diff3_out.stderr.is_empty());
            assert_eq!(stdout_str(&diff3_out), format!("{TC3142_DIFF3_SHA1_OID}\n"));
            let diff3_rb = run_libra_command(&["cat-file", "blob", TC3142_DIFF3_SHA1_OID], root);
            assert_cli_success(&diff3_rb, "cat-file blob TC-3142 diff3 result");
            assert_eq!(diff3_rb.stdout, TC3142_EXPECTED_DIFF3_CONFLICT.as_bytes());
        }

        // AC4, AC5, AC6: index, refs, HEAD, and worktree snapshots remain unchanged.
        assert_eq!(
            index_before,
            fs::read(root.join(".libra/index")).expect("read index after"),
            "{fmt_tag} AC4: index unchanged"
        );
        assert_eq!(
            refs_before,
            run_libra_command(&["show-ref"], root).stdout,
            "{fmt_tag} AC5: refs unchanged"
        );
        assert_eq!(
            head_before,
            run_libra_command(&["rev-parse", "HEAD"], root).stdout,
            "{fmt_tag} AC5: HEAD unchanged"
        );
        assert_eq!(
            worktree_before,
            snapshot_worktree_files(root),
            "{fmt_tag} AC6: worktree unchanged"
        );
    }

    // Linked worktree parity (SHA-256): custom `-L` conflict persists into shared SHA-256
    // object store without modifying linked index, refs, or working tree.
    let base_dir = tempfile::tempdir().expect("tempdir sha256 linked label write");
    let main_root = base_dir.path().join("main");
    let linked_root = base_dir.path().join("wt256_labels");
    fs::create_dir_all(&main_root).expect("create main_root");
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256"], &main_root),
        "init sha256 main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Merge File Tester"], &main_root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "mf@example.com"], &main_root),
        "config user.email",
    );
    fs::write(main_root.join("orig.txt"), b"line1\norig\nline3\n").expect("write orig");
    fs::write(main_root.join("new2.txt"), b"line1\nours\nline3\n").expect("write new2");
    fs::write(main_root.join("new3.txt"), b"line1\ntheirs\nline3\n").expect("write new3");
    assert_cli_success(
        &run_libra_command(&["add", "orig.txt", "new2.txt", "new3.txt"], &main_root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init sha256", "--no-verify"], &main_root),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "wt256_labels",
                "--path",
                linked_root.to_str().expect("utf8 path"),
            ],
            &main_root,
        ),
        "worktree add sha256",
    );
    let wt_index_before = fs::read(linked_root.join(".libra/index")).expect("wt index before");
    let wt_out = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-L",
            "label1",
            "-L",
            "label2",
            "-L",
            "label3",
            ":new2.txt",
            ":orig.txt",
            ":new3.txt",
        ],
        &linked_root,
    );
    assert_eq!(wt_out.status.code(), Some(1));
    assert!(wt_out.stderr.is_empty());
    assert_eq!(stdout_str(&wt_out), format!("{TC3142_SHA256_OID}\n"));
    let wt_rb = run_libra_command(&["cat-file", "blob", TC3142_SHA256_OID], &linked_root);
    assert_cli_success(&wt_rb, "cat-file blob sha256 linked worktree");
    assert_eq!(wt_rb.stdout, TC3142_EXPECTED_CONFLICT.as_bytes());
    assert_eq!(
        wt_index_before,
        fs::read(linked_root.join(".libra/index")).expect("wt index after")
    );

    // Forward-only recovery contract on stdout write fault: persisted blob stays intact.
    {
        let fault_repo = init_object_merge_fixture_repo(false);
        let fault_root = fault_repo.path();
        assert_ne!(
            run_libra_command(&["cat-file", "-e", TC3142_SHA1_OID], fault_root)
                .status
                .code(),
            Some(0),
            "custom-label blob must not pre-exist before fault test"
        );
        let (pipe_reader, pipe_writer) = std::io::pipe().expect("create stdout fault pipe");
        drop(pipe_reader);
        let mut cmd = super::base_libra_command(
            &[
                "merge-file",
                "--object-id",
                "-L",
                "label1",
                "-L",
                "label2",
                "-L",
                "label3",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            fault_root,
        );
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::from(pipe_writer));
        cmd.stderr(std::process::Stdio::piped());
        let fault_out = cmd
            .spawn()
            .expect("spawn with broken stdout pipe")
            .wait_with_output()
            .expect("wait with broken stdout pipe");
        assert_eq!(
            fault_out.status.code(),
            Some(128),
            "stdout write failure after custom-label blob put must exit 128, stderr={}",
            String::from_utf8_lossy(&fault_out.stderr)
        );
        let readback_after_fault =
            run_libra_command(&["cat-file", "blob", TC3142_SHA1_OID], fault_root);
        assert_cli_success(
            &readback_after_fault,
            "persisted custom-label blob must survive stdout write failure without auto-deletion",
        );
        assert_eq!(
            readback_after_fault.stdout,
            TC3142_EXPECTED_CONFLICT.as_bytes()
        );
    }
}

// ===========================================================================
// Issue #554 M554-23: custom `-L` label conflict non-`-p` `--json` output
// ===========================================================================

#[test]
fn issue_554_object_write_labels_structured() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_oid = if sha256 {
            TC3142_SHA256_OID
        } else {
            TC3142_SHA1_OID
        };

        let repo_human = init_object_merge_fixture_repo(sha256);
        let human_out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                "-L",
                "label1",
                "-L",
                "label2",
                "-L",
                "label3",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            repo_human.path(),
        );
        assert_eq!(human_out.status.code(), Some(1));
        let human_oid = stdout_str(&human_out).trim().to_string();
        assert_eq!(human_oid, expected_oid);

        let repo_json = init_object_merge_fixture_repo(sha256);
        let root_json = repo_json.path();
        let index_before = fs::read(root_json.join(".libra/index")).expect("index before");

        // AC1..AC5: --json returns oid matching human oid, conflict=true, written=true, exit 1.
        let json_out = run_libra_command(
            &[
                "--json",
                "merge-file",
                "--object-id",
                "-L",
                "label1",
                "-L",
                "label2",
                "-L",
                "label3",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root_json,
        );
        assert_eq!(
            json_out.status.code(),
            Some(1),
            "{fmt_tag} AC5: custom-label conflict --json must exit 1, stderr={}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        assert!(
            json_out.stderr.is_empty(),
            "{fmt_tag}: custom-label conflict --json stderr must stay empty"
        );
        let parsed = parse_json_stdout(&json_out);
        assert_eq!(parsed["ok"], serde_json::json!(true));
        assert_eq!(parsed["command"], serde_json::json!("merge-file"));
        let oid = parsed["data"]["oid"]
            .as_str()
            .expect("AC1: --json must return data.oid");
        assert_eq!(
            oid, human_oid,
            "{fmt_tag} AC2: --json oid must match human oid"
        );
        assert_eq!(
            parsed["data"]["conflict"].as_bool(),
            Some(true),
            "{fmt_tag} AC3: conflict must be true"
        );
        assert_eq!(
            parsed["data"]["written"].as_bool(),
            Some(true),
            "{fmt_tag} AC4: written must be true"
        );
        assert!(
            parsed["data"].get("merged").is_none(),
            "{fmt_tag}: non-p custom-label conflict --json must omit merged"
        );

        let rb = run_libra_command(&["cat-file", "blob", oid], root_json);
        assert_cli_success(&rb, "cat-file blob from --json custom-label conflict oid");
        assert_eq!(rb.stdout, TC3142_EXPECTED_CONFLICT.as_bytes());
        assert_eq!(
            index_before,
            fs::read(root_json.join(".libra/index")).expect("index after")
        );
    }
}

// ===========================================================================
// Issue #554 M554-25: custom `-L` label conflict non-`-p` `--machine` output
// ===========================================================================

#[test]
fn issue_554_object_write_labels_machine() {
    for sha256 in [false, true] {
        let fmt_tag = if sha256 { "sha256" } else { "sha1" };
        let expected_oid = if sha256 {
            TC3142_SHA256_OID
        } else {
            TC3142_SHA1_OID
        };

        let repo_human = init_object_merge_fixture_repo(sha256);
        let human_out = run_libra_command(
            &[
                "merge-file",
                "--object-id",
                "-L",
                "label1",
                "-L",
                "label2",
                "-L",
                "label3",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            repo_human.path(),
        );
        assert_eq!(human_out.status.code(), Some(1));
        let human_oid = stdout_str(&human_out).trim().to_string();
        assert_eq!(human_oid, expected_oid);

        let repo_machine = init_object_merge_fixture_repo(sha256);
        let root_machine = repo_machine.path();
        let index_before = fs::read(root_machine.join(".libra/index")).expect("index before");

        // AC1..AC7: --machine returns oid matching human oid, conflict=true, written=true,
        // single-line parseable NDJSON with no bare oid mixed in, exit 1.
        let machine_out = run_libra_command(
            &[
                "--machine",
                "merge-file",
                "--object-id",
                "-L",
                "label1",
                "-L",
                "label2",
                "-L",
                "label3",
                ":new2.txt",
                ":orig.txt",
                ":new3.txt",
            ],
            root_machine,
        );
        assert_eq!(
            machine_out.status.code(),
            Some(1),
            "{fmt_tag} AC7: custom-label conflict --machine must exit 1, stderr={}",
            String::from_utf8_lossy(&machine_out.stderr)
        );
        assert!(
            machine_out.stderr.is_empty(),
            "{fmt_tag}: custom-label conflict --machine stderr must stay empty"
        );
        let ndjson = parse_ndjson_single_line(&machine_out, "M554-25 custom-label conflict");
        let oid = ndjson["data"]["oid"]
            .as_str()
            .expect("AC1: --machine must return data.oid");
        assert_eq!(
            oid, human_oid,
            "{fmt_tag} AC2: --machine oid must match human oid"
        );
        assert_eq!(
            ndjson["data"]["conflict"].as_bool(),
            Some(true),
            "{fmt_tag} AC3: conflict must be true"
        );
        assert_eq!(
            ndjson["data"]["written"].as_bool(),
            Some(true),
            "{fmt_tag} AC4: written must be true"
        );
        assert!(
            ndjson["data"].get("merged").is_none(),
            "{fmt_tag}: non-p custom-label conflict --machine must omit merged"
        );

        let rb = run_libra_command(&["cat-file", "blob", oid], root_machine);
        assert_cli_success(
            &rb,
            "cat-file blob from --machine custom-label conflict oid",
        );
        assert_eq!(rb.stdout, TC3142_EXPECTED_CONFLICT.as_bytes());
        assert_eq!(
            index_before,
            fs::read(root_machine.join(".libra/index")).expect("index after")
        );
    }
}

#[test]
fn merge_file_structured_stdout_rejects_non_utf8_losslessly() {
    let repo = init_repo();
    let root = repo.path();

    let base = b"line1\n\xff\xfe\nline3\n";
    let ours = b"line1-ours\n\xff\xfe\nline3\n";
    let theirs = b"line1\n\xff\xfe\nline3-theirs\n";
    let expected = b"line1-ours\n\xff\xfe\nline3-theirs\n";

    fs::write(root.join("base.bin"), base).expect("write base.bin");
    fs::write(root.join("ours.bin"), ours).expect("write ours.bin");
    fs::write(root.join("theirs.bin"), theirs).expect("write theirs.bin");
    assert_cli_success(
        &run_libra_command(&["add", "base.bin", "ours.bin", "theirs.bin"], root),
        "stage non-utf8 blobs",
    );

    // 1. Raw `-p` preserves exact non-UTF-8 bytes in both file mode and `--object-id` mode.
    let raw_file = run_libra_command(
        &["merge-file", "-p", "ours.bin", "base.bin", "theirs.bin"],
        root,
    );
    assert_cli_success(&raw_file, "raw file -p non-utf8");
    assert_eq!(raw_file.stdout, expected);

    let raw_oid = run_libra_command(
        &[
            "merge-file",
            "--object-id",
            "-p",
            ":ours.bin",
            ":base.bin",
            ":theirs.bin",
        ],
        root,
    );
    assert_cli_success(&raw_oid, "raw --object-id -p non-utf8");
    assert_eq!(raw_oid.stdout, expected);

    // 2. Structured `-p` (`--json` / `--machine`) rejects non-UTF-8 explicitly
    //    without emitting U+FFFD replacement characters in either mode.
    for (mode_flag, extra_args) in [
        ("--json", vec!["ours.bin", "base.bin", "theirs.bin"]),
        ("--machine", vec!["ours.bin", "base.bin", "theirs.bin"]),
        (
            "--json",
            vec!["--object-id", ":ours.bin", ":base.bin", ":theirs.bin"],
        ),
        (
            "--machine",
            vec!["--object-id", ":ours.bin", ":base.bin", ":theirs.bin"],
        ),
    ] {
        let mut argv = vec![mode_flag, "merge-file", "-p"];
        argv.extend_from_slice(&extra_args);
        let out = run_libra_command(&argv, root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{argv:?}: expected exit 128 for non-UTF-8 structured -p, stdout={:?}, stderr={:?}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{argv:?}: stdout must be empty on non-UTF-8 rejection, got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            !out.stdout.windows(3).any(|w| w == "\u{fffd}".as_bytes())
                && !out.stderr.windows(3).any(|w| w == "\u{fffd}".as_bytes()),
            "{argv:?}: output must not contain U+FFFD replacement characters"
        );
        let stderr_text = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr_text.contains("non-UTF-8"),
            "{argv:?}: expected non-UTF-8 error detail, got: {stderr_text}"
        );
    }

    // 3. Non-`-p` `--object-id` with `--json` / `--machine` persists the exact
    //    non-UTF-8 bytes losslessly and reports the resulting blob OID.
    for mode_flag in ["--json", "--machine"] {
        let out = run_libra_command(
            &[
                mode_flag,
                "merge-file",
                "--object-id",
                ":ours.bin",
                ":base.bin",
                ":theirs.bin",
            ],
            root,
        );
        assert_cli_success(&out, &format!("{mode_flag} --object-id non-p non-utf8"));
        let parsed = if mode_flag == "--json" {
            parse_json_stdout(&out)
        } else {
            parse_ndjson_single_line(&out, "non-utf8 --object-id --machine")
        };
        assert_eq!(parsed["ok"], serde_json::json!(true));
        assert_eq!(parsed["data"]["conflict"], serde_json::json!(false));
        assert_eq!(parsed["data"]["written"], serde_json::json!(true));
        assert!(parsed["data"].get("merged").is_none());
        let oid = parsed["data"]["oid"]
            .as_str()
            .expect("data.oid must be present");
        let cat = run_libra_command(&["cat-file", "blob", oid], root);
        assert_cli_success(&cat, "cat-file non-utf8 merged blob");
        assert_eq!(
            cat.stdout, expected,
            "{mode_flag}: stored blob must match exact non-UTF-8 bytes losslessly"
        );
    }
}
