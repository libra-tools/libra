//! Integration tests for `libra merge-file`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, path::Path, process::Output};

use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, create_committed_repo_via_cli, parse_json_stdout, run_libra_command,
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
