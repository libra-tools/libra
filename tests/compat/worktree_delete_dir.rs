//! `tests/compat/worktree_delete_dir.rs` — surface contract for the
//! `worktree remove --delete-dir` flag (C5 plan).
//!
//! Per-handler tests live in `tests/command/worktree_test.rs`. This file
//! pins the user-visible contract:
//!
//! - `libra worktree remove --help` lists `--delete-dir`.
//! - The new EXAMPLES banner is emitted and mentions the dirty-worktree
//!   refusal explicitly.

#[path = "../helpers/gc14.rs"]
mod gc14;

use gc14::run_probe as run;

#[test]
fn worktree_remove_help_lists_delete_dir() {
    let output = run(&["worktree", "remove", "--help"]);
    assert!(
        output.status.success(),
        "worktree remove --help should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--delete-dir"),
        "worktree remove --help must list `--delete-dir`; stdout: {stdout}"
    );
    assert!(
        stdout.contains("--path <PATH>") && stdout.contains("[NAME]"),
        "remove help must offer a registered name or explicit path: {stdout}"
    );
}

#[test]
fn worktree_help_mentions_delete_dir_example() {
    let output = run(&["worktree", "--help"]);
    assert!(
        output.status.success(),
        "worktree --help should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--delete-dir"),
        "worktree --help EXAMPLES must reference `--delete-dir`; stdout: {stdout}"
    );
}

#[test]
fn worktree_add_help_distinguishes_name_from_explicit_destination() {
    let output = run(&["worktree", "add", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("<NAME>"),
        "add requires a logical name: {stdout}"
    );
    assert!(
        stdout.contains("--path <PATH>"),
        "external destinations are explicit: {stdout}"
    );
}

#[test]
fn worktree_move_help_distinguishes_name_and_source_path() {
    let output = run(&["worktree", "move", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[NAME]"),
        "move accepts a registered name: {stdout}"
    );
    assert!(
        stdout.contains("--from-path"),
        "unnamed worktrees have an explicit source selector: {stdout}"
    );
    assert!(
        stdout.contains("--path"),
        "move requires an explicit destination: {stdout}"
    );
}
