//! End-to-end coverage for merge-message source, editing, and cleanup options.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{fs, path::Path};

use libra::common_utils::parse_commit_msg;
use tempfile::{TempDir, tempdir};

#[cfg(unix)]
use super::run_libra_command_with_stdin_and_env;
use super::{assert_cli_success, commit_file, configure_identity_via_cli, run_libra_command};

#[cfg(unix)]
const SIGNOFF: &str = "Signed-off-by: Test User <test@example.com>";

fn divergent_merge_repo() -> TempDir {
    let repo = tempdir().expect("create merge message repository");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], path),
        "initialize merge message repository",
    );
    configure_identity_via_cli(path);
    commit_file(path, "base.txt", "base\n", "base");
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature branch",
    );
    commit_file(path, "feature.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "return to main branch",
    );
    commit_file(path, "main.txt", "main\n", "main change");
    repo
}

fn conflicted_merge_repo() -> TempDir {
    let repo = tempdir().expect("create conflicted merge message repository");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], path),
        "initialize conflicted merge message repository",
    );
    configure_identity_via_cli(path);
    commit_file(path, "shared.txt", "base\n", "base");
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature branch",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature branch",
    );
    commit_file(path, "shared.txt", "feature\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "return to main branch",
    );
    commit_file(path, "shared.txt", "main\n", "main change");
    repo
}

fn head_message(repo: &Path) -> String {
    let output = run_libra_command(&["cat-file", "-p", "HEAD"], repo);
    assert_cli_success(&output, "read merge commit");
    let raw = String::from_utf8(output.stdout).expect("commit object must be utf-8");
    let (_, message) = raw
        .split_once("\n\n")
        .expect("commit object must contain a message separator");
    parse_commit_msg(message).0.trim_end().to_string()
}

#[cfg(unix)]
fn write_editor(repo: &Path, name: &str, body: &str) -> String {
    let path = repo.join(name);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s' '{}' > \"$1\"\n",
            body.replace('\'', "'\\''")
        ),
    )
    .expect("write merge editor script");
    let mut permissions = fs::metadata(&path)
        .expect("read merge editor script metadata")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("make merge editor script executable");
    path.to_string_lossy().into_owned()
}

#[test]
fn merge_message_options_file_reads_contents_and_rejects_dash_m() {
    let repo = divergent_merge_repo();
    let path = repo.path();
    let message_file = path.join("merge-message.txt");
    fs::write(&message_file, "message from file\n\nwith a body\n")
        .expect("write merge message file");
    let message_file = message_file.to_string_lossy().into_owned();

    assert_cli_success(
        &run_libra_command(&["merge", "-F", &message_file, "feature"], path),
        "merge with message file",
    );
    assert_eq!(
        head_message(path),
        "message from file\n\nwith a body",
        "-F must use the file contents as the merge message"
    );

    let repo = divergent_merge_repo();
    let output = run_libra_command(
        &["merge", "-m", "inline", "-F", &message_file, "feature"],
        repo.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(129),
        "-m and -F must be mutually exclusive: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn merge_message_options_into_name_changes_only_the_generated_target_name() {
    let repo = divergent_merge_repo();
    assert_cli_success(
        &run_libra_command(&["merge", "--into-name", "release", "feature"], repo.path()),
        "merge with a custom destination name",
    );
    assert_eq!(
        head_message(repo.path()),
        "Merge branch 'feature' into release",
        "--into-name must change the generated destination name"
    );
}

#[test]
fn merge_message_options_cleanup_modes_use_the_shared_cleanup_contract() {
    for (mode, raw, expected, absent) in [
        (
            "strip",
            "subject   \n\n# comment\n\nbody   \n\n\ntrailing   \n",
            "subject\n\nbody\n\ntrailing",
            "# comment",
        ),
        (
            "whitespace",
            "subject   \n\n# comment\n\nbody   \n",
            "subject\n\n# comment\n\nbody",
            "this text is absent",
        ),
        (
            "default",
            "subject   \n\n# comment\n\nbody   \n",
            "subject\n\n# comment\n\nbody",
            "this text is absent",
        ),
    ] {
        let repo = divergent_merge_repo();
        let path = repo.path();
        let message_file = path.join(format!("{mode}.txt"));
        fs::write(&message_file, raw).expect("write cleanup fixture");
        let message_file = message_file.to_string_lossy().into_owned();
        let cleanup = format!("--cleanup={mode}");
        assert_cli_success(
            &run_libra_command(&["merge", "-F", &message_file, &cleanup, "feature"], path),
            "merge with cleanup mode",
        );
        let message = head_message(path);
        assert_eq!(
            message, expected,
            "--cleanup={mode} must match shared cleanup"
        );
        assert!(
            !message.contains(absent),
            "--cleanup={mode} unexpectedly retained {absent:?}: {message}"
        );
    }

    let repo = divergent_merge_repo();
    let path = repo.path();
    let message_file = path.join("verbatim.txt");
    let raw = "subject   \n\n# comment\n\nbody   \n";
    fs::write(&message_file, raw).expect("write verbatim fixture");
    let message_file = message_file.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(
            &[
                "merge",
                "-F",
                &message_file,
                "--cleanup=verbatim",
                "feature",
            ],
            path,
        ),
        "merge with verbatim cleanup",
    );
    assert_eq!(
        head_message(path),
        raw.trim_end(),
        "verbatim cleanup must preserve whitespace and comment lines"
    );
}

#[cfg(unix)]
#[test]
fn merge_message_options_scissors_truncates_an_edited_message() {
    let repo = divergent_merge_repo();
    let path = repo.path();
    let message_file = path.join("scissors.txt");
    fs::write(
        &message_file,
        "subject   \n# ------------------------ >8 ------------------------\nafter scissors\n",
    )
    .expect("write scissors fixture");
    let message_file = message_file.to_string_lossy().into_owned();
    let editor = path.join("no-op-merge-editor.sh");
    fs::write(&editor, "#!/bin/sh\nexit 0\n").expect("write no-op merge editor");
    let mut permissions = fs::metadata(&editor)
        .expect("read no-op merge editor metadata")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&editor, permissions).expect("make no-op merge editor executable");
    let editor = editor.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command_with_stdin_and_env(
            &[
                "merge",
                "--edit",
                "-F",
                &message_file,
                "--cleanup=scissors",
                "feature",
            ],
            path,
            "",
            &[("GIT_EDITOR", editor.as_str())],
        ),
        "merge with edited scissors cleanup",
    );
    assert_eq!(
        head_message(path),
        "subject",
        "scissors cleanup must truncate at the marker when an editor is used"
    );
}

#[cfg(unix)]
#[test]
fn merge_message_options_edit_uses_editor_and_rejects_an_empty_result() {
    let repo = divergent_merge_repo();
    let path = repo.path();
    let editor = write_editor(
        path,
        "merge-editor.sh",
        "edited subject\n# hidden\n\nedited body\n",
    );
    assert_cli_success(
        &run_libra_command_with_stdin_and_env(
            &["merge", "--edit", "feature"],
            path,
            "",
            &[("GIT_EDITOR", editor.as_str())],
        ),
        "merge with editor",
    );
    assert_eq!(
        head_message(path),
        "edited subject\n\nedited body",
        "--edit must use the edited, comment-cleaned message"
    );

    let repo = divergent_merge_repo();
    let path = repo.path();
    let editor = write_editor(path, "empty-merge-editor.sh", "\n# no message\n");
    let output = run_libra_command_with_stdin_and_env(
        &["merge", "--edit", "feature"],
        path,
        "",
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(
        output.status.code(),
        Some(128),
        "an empty editor result must abort the merge: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn merge_message_options_continue_replays_file_message_and_allows_edit() {
    let repo = conflicted_merge_repo();
    let path = repo.path();
    let message_file = path.join("conflict-message.txt");
    fs::write(
        &message_file,
        "stored subject\n\n# stripped comment\n\nstored body\n",
    )
    .expect("write conflict message file");
    let message_file = message_file.to_string_lossy().into_owned();
    let conflict = run_libra_command(
        &[
            "merge",
            "--signoff",
            "-F",
            &message_file,
            "--cleanup=strip",
            "feature",
        ],
        path,
    );
    assert_eq!(
        conflict.status.code(),
        Some(1),
        "merge must stop on conflict"
    );
    fs::write(path.join("shared.txt"), "resolved\n").expect("write conflict resolution");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], path),
        "stage conflict resolution",
    );
    let editor = write_editor(
        path,
        "continue-merge-editor.sh",
        "continued subject\n# stripped editor comment\n\ncontinued body\n",
    );
    assert_cli_success(
        &run_libra_command_with_stdin_and_env(
            &["merge", "--continue", "--edit"],
            path,
            "",
            &[("GIT_EDITOR", editor.as_str())],
        ),
        "continue merge with editor",
    );
    assert_eq!(
        head_message(path),
        format!("continued subject\n\ncontinued body\n\n{SIGNOFF}"),
        "--continue must edit the saved message and append signoff after cleanup"
    );
}

#[test]
fn merge_message_options_continue_accepts_a_file_override() {
    let repo = conflicted_merge_repo();
    let path = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], path).status.code(),
        Some(1),
        "merge must stop on conflict"
    );
    fs::write(path.join("shared.txt"), "resolved\n").expect("write conflict resolution");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], path),
        "stage conflict resolution",
    );
    let message_file = path.join("continue-message.txt");
    fs::write(
        &message_file,
        "continued from file\n\n# comment removed\n\nbody\n",
    )
    .expect("write continuation message file");
    let message_file = message_file.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(
            &[
                "merge",
                "--continue",
                "-F",
                &message_file,
                "--cleanup=strip",
            ],
            path,
        ),
        "continue merge with a message file",
    );
    assert_eq!(
        head_message(path),
        "continued from file\n\nbody",
        "-F must override the saved message while continuing a merge"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #977 (I977-01): truncated merge shortlog `(<N> commits)` + `  ...`
// ─────────────────────────────────────────────────────────────────────────────

fn multi_commit_side_branch_repo(side_commits: usize) -> TempDir {
    let repo = tempdir().expect("create multi-commit merge repo");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], path),
        "init repo",
    );
    configure_identity_via_cli(path);
    commit_file(path, "f.txt", "base\n", "init");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], path),
        "switch -c left",
    );
    for i in 1..=side_commits {
        commit_file(path, "f.txt", &format!("left-{i}\n"), &format!("Left #{i}"));
    }
    assert_cli_success(&run_libra_command(&["switch", "main"], path), "switch main");
    commit_file(path, "m.txt", "main\n", "Main change");
    repo
}

#[test]
fn merge_shortlog_scan_limit_error_is_stable() {
    use libra::utils::error::{CliError, CliErrorCategory, StableErrorCode};

    let code = StableErrorCode::MergeShortlogScanLimitExceeded;
    assert_eq!(code.as_str(), "LBR-MERGE-001");
    assert_eq!(code.category(), CliErrorCategory::Cli);
    assert!(
        code.description()
            .contains("reduce the merge range and retry"),
        "description must carry actionable guidance: {}",
        code.description()
    );

    let err = CliError::fatal("merge shortlog scan exceeded maximum commit limit (100000)")
        .with_stable_code(code)
        .with_exit_code(128)
        .with_hint("reduce the merge range and retry");
    assert_eq!(err.exit_code(), 128);
    assert_eq!(err.stable_code(), code);
    let rendered = err.render_report();
    assert!(
        rendered.contains("Error-Code: LBR-MERGE-001"),
        "rendered error must include LBR-MERGE-001:\n{rendered}"
    );
    assert!(
        rendered.contains("Hint: reduce the merge range and retry"),
        "rendered error must include fixed hint:\n{rendered}"
    );
    let json = err.render_json();
    let parsed: serde_json::Value =
        serde_json::from_str(&json).expect("JSON error envelope must parse");
    assert_eq!(parsed["error_code"], "LBR-MERGE-001");
    assert_eq!(parsed["category"], "cli");
    assert_eq!(parsed["exit_code"], 128);
    assert_eq!(
        parsed["hints"],
        serde_json::json!(["reduce the merge range and retry"])
    );
}

#[test]
fn merge_log_three_reports_commit_count() {
    let repo = multi_commit_side_branch_repo(5);
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["merge", "--log=3", "--no-ff", "-m", "Merge left", "left"],
            path,
        ),
        "merge --log=3",
    );
    let msg = head_message(path);
    assert!(
        msg.lines().any(|line| line == "* left: (5 commits)"),
        "expected `* left: (5 commits)` in:\n{msg}"
    );
}

#[test]
fn merge_log_three_ends_with_ellipsis() {
    let repo = multi_commit_side_branch_repo(5);
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["merge", "--log=3", "--no-ff", "-m", "Merge left", "left"],
            path,
        ),
        "merge --log=3",
    );
    let msg = head_message(path);
    let expected = "Merge left\n\n* left: (5 commits)\n  Left #5\n  Left #4\n  Left #3\n  ...";
    assert_eq!(
        msg, expected,
        "truncated merge --log=3 message must match Git verbatim"
    );
}

#[test]
fn merge_log_config_truncates_with_count() {
    let repo = multi_commit_side_branch_repo(3);
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.log", "2"], path),
        "set merge.log=2",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "left"], path),
        "merge with merge.log=2",
    );
    let msg = head_message(path);
    assert!(
        msg.lines().any(|line| line == "* left: (3 commits)"),
        "expected `* left: (3 commits)` in:\n{msg}"
    );
    assert_eq!(
        msg.lines().last(),
        Some("  ..."),
        "expected trailing `  ...` in:\n{msg}"
    );
}

#[test]
fn merge_no_log_has_no_count_or_ellipsis() {
    let repo = multi_commit_side_branch_repo(5);
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-log", "--no-ff", "-m", "Merge left", "left"],
            path,
        ),
        "merge --no-log",
    );
    let msg = head_message(path);
    assert_eq!(msg, "Merge left");
    assert!(!msg.contains("* left"));
    assert!(!msg.contains("commits)"));
    assert!(!msg.contains("  ..."));
}

// ---------------------------------------------------------------------------
// issues/974 I974-01: decorated merge subjects & shortlog headers
// ---------------------------------------------------------------------------

fn head_subject(repo: &Path) -> String {
    let out = run_libra_command(&["log", "-1", "--format=%s"], repo);
    assert_cli_success(&out, "log -1 --format=%s");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn head_oid(repo: &Path) -> String {
    let out = run_libra_command(&["rev-parse", "HEAD"], repo);
    assert_cli_success(&out, "rev-parse HEAD");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn head_tree_oid(repo: &Path) -> String {
    let out = run_libra_command(&["rev-parse", "HEAD^{tree}"], repo);
    assert_cli_success(&out, "rev-parse HEAD^{tree}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn head_parents(repo: &Path) -> Vec<String> {
    let out = run_libra_command(&["log", "-1", "--format=%P"], repo);
    assert_cli_success(&out, "log -1 --format=%P");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect()
}

fn i974_diverged_repo(branch_name: &str, commit_msg: &str) -> TempDir {
    let repo = tempdir().expect("create i974 repo");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], path),
        "init",
    );
    configure_identity_via_cli(path);
    commit_file(path, "base.txt", "base\n", "init");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", branch_name], path),
        "switch -c",
    );
    commit_file(path, "side.txt", "side\n", commit_msg);
    assert_cli_success(&run_libra_command(&["switch", "main"], path), "switch main");
    commit_file(path, "main.txt", "main\n", "Main change");
    repo
}

#[test]
fn explicit_message_overrides_decorated_subject() {
    let repo = i974_diverged_repo("left", "Left #1");
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-ff", "-m", "explicit title", "left"],
            repo.path(),
        ),
        "merge -m",
    );
    assert_eq!(head_subject(repo.path()), "explicit title");
}

#[test]
fn merge_branch_subject_is_decorated() {
    let repo = i974_diverged_repo("left", "Left #1");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "left"], repo.path()),
        "merge branch",
    );
    assert_eq!(head_subject(repo.path()), "Merge branch 'left'");
}

#[test]
fn merge_tag_subject_is_decorated() {
    let repo = i974_diverged_repo("left", "c2");
    assert_cli_success(
        &run_libra_command(&["tag", "c2", "left"], repo.path()),
        "tag c2",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "c2"], repo.path()),
        "merge tag c2",
    );
    assert_eq!(head_subject(repo.path()), "Merge tag 'c2'");
}

#[test]
fn merge_commit_subject_is_decorated() {
    let repo = i974_diverged_repo("left", "Left #1");
    let sha =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "left"], repo.path()).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", &sha], repo.path()),
        "merge raw oid",
    );
    assert_eq!(head_subject(repo.path()), format!("Merge commit '{sha}'"));
}

#[test]
fn merge_continue_fallback_uses_decorated_subject() {
    let repo = conflicted_merge_repo();
    let path = repo.path();
    let conflict = run_libra_command(&["merge", "feature"], path);
    assert!(!conflict.status.success(), "expected merge conflict");

    // Strip the saved message from merge-state.json so `--continue` exercises
    // the fallback subject generation path.
    let state_path = path.join(".libra/merge-state.json");
    let raw = fs::read_to_string(&state_path).expect("read merge-state.json");
    let mut json: serde_json::Value = serde_json::from_str(&raw).expect("parse merge-state.json");
    json.as_object_mut().expect("object").remove("message");
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&json).expect("serialize"),
    )
    .expect("write merge-state.json");

    fs::write(path.join("shared.txt"), "resolved\n").expect("resolve conflict");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], path),
        "add resolved",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], path),
        "merge --continue",
    );
    assert_eq!(head_subject(path), "Merge branch 'feature'");
}

fn octopus_three_way_repo() -> (TempDir, String) {
    let repo = tempdir().expect("octopus repo");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], path),
        "init",
    );
    configure_identity_via_cli(path);
    commit_file(path, "base.txt", "base\n", "base");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "b1"], path),
        "switch b1",
    );
    commit_file(path, "b1.txt", "b1\n", "b1 commit");

    assert_cli_success(&run_libra_command(&["switch", "main"], path), "switch main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "b2"], path),
        "switch b2",
    );
    commit_file(path, "b2.txt", "b2\n", "b2 commit");
    assert_cli_success(&run_libra_command(&["tag", "t2"], path), "tag t2");
    let b2_sha = head_oid(path);

    assert_cli_success(&run_libra_command(&["switch", "main"], path), "switch main");
    commit_file(path, "main.txt", "main\n", "main commit");
    (repo, b2_sha)
}

#[test]
fn octopus_subject_uses_decorated_labels() {
    let (repo, _b2_sha) = octopus_three_way_repo();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "b1", "b2"], repo.path()),
        "octopus merge branches",
    );
    let subject = head_subject(repo.path());
    assert_eq!(subject, "Merge branches 'b1' and 'b2'");
}

#[test]
fn octopus_tag_subject() {
    let (repo, _b2_sha) = octopus_three_way_repo();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "b1", "t2"], repo.path()),
        "octopus merge branch and tag",
    );
    let subject = head_subject(repo.path());
    assert_eq!(subject, "Merge branch 'b1', tag 't2'");
}

#[test]
fn octopus_commit_subject() {
    let (repo, b2_sha) = octopus_three_way_repo();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "b1", &b2_sha], repo.path()),
        "octopus merge branch and commit",
    );
    let subject = head_subject(repo.path());
    assert_eq!(subject, format!("Merge branch 'b1', commit '{b2_sha}'"));
}

#[test]
fn merge_full_oid_subject() {
    let repo = i974_diverged_repo("left", "Left #1");
    let full_sha =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "left"], repo.path()).stdout)
            .trim()
            .to_string();
    assert_eq!(full_sha.len(), 40);
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", &full_sha], repo.path()),
        "merge full oid",
    );
    assert_eq!(
        head_subject(repo.path()),
        format!("Merge commit '{full_sha}'")
    );
}

#[test]
fn tc1795_tag_subject() {
    let repo = i974_diverged_repo("side", "c2");
    assert_cli_success(
        &run_libra_command(&["tag", "c2", "side"], repo.path()),
        "tag c2",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "c2"], repo.path()),
        "merge c2",
    );
    assert_eq!(head_subject(repo.path()), "Merge tag 'c2'");
}

#[test]
fn branch_default_subject() {
    let repo = i974_diverged_repo("side", "Side #1");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "side"], repo.path()),
        "merge side",
    );
    assert_eq!(head_subject(repo.path()), "Merge branch 'side'");
}

#[test]
fn full_oid_subject() {
    let repo = i974_diverged_repo("side", "Side #1");
    let full_sha =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "side"], repo.path()).stdout)
            .trim()
            .to_string();
    assert_eq!(full_sha.len(), 40);
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", &full_sha], repo.path()),
        "merge full sha",
    );
    assert_eq!(
        head_subject(repo.path()),
        format!("Merge commit '{full_sha}'")
    );
}

#[test]
fn merge_tree_and_parents_unchanged() {
    let repo_auto = i974_diverged_repo("side", "Side #1");
    let repo_explicit = i974_diverged_repo("side", "Side #1");

    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "side"], repo_auto.path()),
        "auto merge",
    );
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-ff", "-m", "explicit", "side"],
            repo_explicit.path(),
        ),
        "explicit merge",
    );
    assert_eq!(
        head_tree_oid(repo_auto.path()),
        head_tree_oid(repo_explicit.path()),
        "decorated subject must not alter merged tree"
    );
}

#[test]
fn merge_parents_unchanged() {
    let repo = i974_diverged_repo("side", "Side #1");
    let main_before = head_oid(repo.path());
    let side_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "side"], repo.path()).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "side"], repo.path()),
        "merge side",
    );
    assert_eq!(head_parents(repo.path()), vec![main_before, side_oid]);
}

#[test]
fn no_edit_keeps_existing_message() {
    let repo = divergent_merge_repo();
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "merge",
                "--no-commit",
                "-m",
                "preexisting message",
                "feature",
            ],
            path,
        ),
        "merge --no-commit -m",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue", "--no-edit"], path),
        "merge --continue --no-edit",
    );
    assert_eq!(head_message(path), "preexisting message");
}

#[test]
fn continue_keeps_existing_message() {
    let repo = conflicted_merge_repo();
    let path = repo.path();
    let conflict = run_libra_command(&["merge", "-m", "kept across conflict", "feature"], path);
    assert!(!conflict.status.success(), "expected conflict");
    fs::write(path.join("shared.txt"), "resolved\n").expect("write resolved");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], path),
        "add resolved",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], path),
        "merge --continue",
    );
    assert_eq!(head_subject(path), "kept across conflict");
    assert!(
        !head_message(path).contains("Merge branch"),
        "existing merge message must not be overwritten by decorated subject"
    );
}

#[test]
fn remote_tracking_short_name_subject() {
    let remote = tempdir().expect("remote repo");
    let local = tempdir().expect("local repo");

    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], remote.path()),
        "init remote",
    );
    configure_identity_via_cli(remote.path());
    commit_file(remote.path(), "base.txt", "base\n", "base");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "x"], remote.path()),
        "remote switch x",
    );
    commit_file(remote.path(), "x.txt", "remote x\n", "remote x change");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], remote.path()),
        "remote switch main",
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                remote.path().to_str().expect("utf8 remote"),
                local.path().to_str().expect("utf8 local"),
            ],
            remote.path(),
        ),
        "clone local",
    );
    configure_identity_via_cli(local.path());
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], local.path()),
        "disable vault signing on cloned local",
    );
    commit_file(local.path(), "local.txt", "local\n", "local change");
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], local.path()),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "origin/x"], local.path()),
        "merge origin/x",
    );
    assert_eq!(
        head_subject(local.path()),
        "Merge remote-tracking branch 'origin/x'"
    );
}

fn setup_corrupt_annotated_tag_repo() -> (TempDir, String) {
    let repo = i974_diverged_repo("left", "Left #1");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "atag", "-m", "Release note", "left"], path),
        "create annotated tag",
    );
    let show_ref = run_libra_command(&["show-ref", "--tags"], path);
    assert_cli_success(&show_ref, "show-ref --tags");
    let tag_oid = String::from_utf8_lossy(&show_ref.stdout)
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let oid = parts.next()?;
            let name = parts.next()?;
            (name == "refs/tags/atag").then(|| oid.to_string())
        })
        .expect("find refs/tags/atag oid");

    let obj_path = path
        .join(".libra/objects")
        .join(&tag_oid[..2])
        .join(&tag_oid[2..]);
    fs::write(&obj_path, b"corrupt-tag-object-bytes").expect("corrupt tag object");
    let head_before = head_oid(path);
    (repo, head_before)
}

#[test]
fn annotated_tag_read_error_exit() {
    let (repo, _) = setup_corrupt_annotated_tag_repo();
    let out = run_libra_command(&["merge", "--no-ff", "atag"], repo.path());
    assert!(
        !out.status.success(),
        "corrupt annotated tag must exit non-zero"
    );
}

#[test]
fn annotated_tag_read_error_names_tag() {
    let (repo, _) = setup_corrupt_annotated_tag_repo();
    let out = run_libra_command(&["merge", "--no-ff", "atag"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("atag"),
        "error message must name the tag 'atag':\n{stderr}"
    );
}

#[test]
fn annotated_tag_read_error_has_cause() {
    let (repo, _) = setup_corrupt_annotated_tag_repo();
    let out = run_libra_command(&["merge", "--no-ff", "atag"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to load object")
            && (stderr.contains("zlib")
                || stderr.contains("corrupt")
                || stderr.contains("decompress")
                || stderr.contains("invalid")
                || stderr.contains("Error")),
        "error message must include underlying object-load cause:\n{stderr}"
    );
}

#[test]
fn annotated_tag_read_error_no_commit() {
    let (repo, head_before) = setup_corrupt_annotated_tag_repo();
    let out = run_libra_command(&["merge", "--no-ff", "atag"], repo.path());
    assert!(!out.status.success());
    assert_eq!(
        head_oid(repo.path()),
        head_before,
        "HEAD must remain unchanged when annotated tag read fails"
    );
}

#[test]
fn annotated_tag_read_error_fails_closed() {
    let (repo, head_before) = setup_corrupt_annotated_tag_repo();
    let out = run_libra_command(&["merge", "--no-ff", "atag"], repo.path());
    assert!(!out.status.success(), "must exit non-zero");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("atag"), "stderr must name tag:\n{stderr}");
    assert!(
        stderr.contains("failed to load object"),
        "stderr must contain load cause:\n{stderr}"
    );
    assert_eq!(head_oid(repo.path()), head_before, "HEAD must not move");
}

#[test]
fn detached_head_into_suffix() {
    let repo = i974_diverged_repo("left", "Left #1");
    let path = repo.path();
    let main_oid = head_oid(path);
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &main_oid], path),
        "detach HEAD",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "left"], path),
        "merge on detached HEAD",
    );
    assert_eq!(head_subject(path), "Merge branch 'left' into HEAD");
}

#[test]
fn into_name_suppresses_destination() {
    let repo = i974_diverged_repo("side", "Side #1");
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-ff", "--into-name=main", "side"],
            repo.path(),
        ),
        "merge --into-name=main",
    );
    assert_eq!(head_subject(repo.path()), "Merge branch 'side'");
}

#[test]
fn tc1803_log_section_body() {
    let repo = i974_diverged_repo("side", "c2");
    assert_cli_success(
        &run_libra_command(&["tag", "c2", "side"], repo.path()),
        "tag c2",
    );
    assert_cli_success(
        &run_libra_command(
            &["merge", "--log", "-m", "custom message", "--no-ff", "c2"],
            repo.path(),
        ),
        "merge --log -m",
    );
    assert_eq!(
        head_message(repo.path()),
        "custom message\n\n* tag 'c2':\n  c2"
    );
}

#[test]
fn annotated_tag_message_folded() {
    let repo = i974_diverged_repo("left", "Left #1");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "atag", "-m", "Annotated release note", "left"],
            path,
        ),
        "create annotated tag",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--log", "--no-edit", "--no-ff", "atag"], path),
        "merge --log --no-edit atag",
    );
    let msg = head_message(path);
    assert_eq!(
        msg,
        "Merge tag 'atag'\n\nAnnotated release note\n\n* tag 'atag':\n  Left #1"
    );
}

#[test]
fn annotated_tag_section_header() {
    let repo = i974_diverged_repo("left", "Left #1");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "atag", "-m", "Annotated release note", "left"],
            path,
        ),
        "create annotated tag",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--log", "--no-edit", "--no-ff", "atag"], path),
        "merge --log --no-edit atag",
    );
    let msg = head_message(path);
    assert!(
        msg.lines().any(|line| line == "* tag 'atag':"),
        "expected `* tag 'atag':` in:\n{msg}"
    );
}

#[test]
fn no_log_no_shortlog() {
    let repo = i974_diverged_repo("left", "Left #1");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "atag", "-m", "Annotated release note", "left"],
            path,
        ),
        "create annotated tag",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-edit", "--no-ff", "atag"], path),
        "merge --no-edit atag",
    );
    let msg = head_message(path);
    assert_eq!(msg, "Merge tag 'atag'\n\nAnnotated release note");
    assert!(!msg.contains("* tag 'atag':"));
}

#[test]
fn tc1796_tag_subject() {
    let repo = i974_diverged_repo("side", "c2");
    assert_cli_success(
        &run_libra_command(&["tag", "c2", "side"], repo.path()),
        "tag c2",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-edit", "--no-ff", "c2"], repo.path()),
        "merge --no-edit c2",
    );
    assert_eq!(head_subject(repo.path()), "Merge tag 'c2'");
}

#[test]
fn commit_subject_sha256_format() {
    let repo = tempdir().expect("sha256 repo");
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["init", "--object-format", "sha256", "--vault", "false"],
            path,
        ),
        "init sha256",
    );
    configure_identity_via_cli(path);
    commit_file(path, "base.txt", "base\n", "init");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], path),
        "switch left",
    );
    commit_file(path, "l.txt", "left\n", "Left #1");
    let sha256_oid = head_oid(path);
    assert_eq!(
        sha256_oid.len(),
        64,
        "expected 64-hex SHA-256 OID: {sha256_oid}"
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], path), "switch main");
    commit_file(path, "m.txt", "main\n", "Main change");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", &sha256_oid], path),
        "merge sha256 oid",
    );
    assert_eq!(head_subject(path), format!("Merge commit '{sha256_oid}'"));
}

/// CSN-13 (#982 / TC-1843 / t7604#7): column-0 scissors truncation, indented
/// cut-line preservation, explicit `--cleanup=scissors -F` without `-e`,
/// `core.commentChar`, `commit.cleanup` config fallback, trailing `\n`, and
/// conflicted `MERGE_MSG` scissors block.
#[test]
fn csn13_merge_column0_scissors_comment_char_and_trailing_newline() {
    // 1. Explicit `merge --cleanup=scissors -F <msg>` without `-e` truncates
    //    at column-0 cut-line, preserves indented cut-line, honors
    //    `core.commentChar=;`, and preserves a trailing `\n`.
    let repo = divergent_merge_repo();
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "core.commentChar", ";"], path),
        "set core.commentChar=;",
    );
    let msg_file = path.join("tc1843.txt");
    fs::write(
        &msg_file,
        "custom merge\n\n  ; ------------------------ >8 ------------------------\nkeep indented\n; keep comment\n; ------------------------ >8 ------------------------\ndropped tail\n",
    )
    .expect("write tc1843 message file");
    let msg_file_s = msg_file.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(
            &["merge", "--cleanup=scissors", "-F", &msg_file_s, "feature"],
            path,
        ),
        "merge --cleanup=scissors -F without -e",
    );
    let raw_out = run_libra_command(&["cat-file", "commit", "HEAD"], path);
    assert_cli_success(&raw_out, "cat-file commit HEAD");
    let raw = String::from_utf8(raw_out.stdout).expect("utf8 commit");
    let (_, body) = raw.split_once("\n\n").expect("commit body");
    assert_eq!(
        body,
        "custom merge\n\n  ; ------------------------ >8 ------------------------\nkeep indented\n; keep comment\n",
        "explicit merge --cleanup=scissors -F must truncate at column-0 cut-line, keep indented cut-line and comments above it, and preserve trailing newline"
    );

    // 2. Same with `-e` (`--edit`) + no-op editor + `core.commentChar=;`.
    #[cfg(unix)]
    {
        let repo = divergent_merge_repo();
        let path = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "core.commentChar", ";"], path),
            "set core.commentChar=;",
        );
        let msg_file = path.join("tc1843-edit.txt");
        fs::write(
            &msg_file,
            "edited merge\n  ; ------------------------ >8 ------------------------\nkept\n; ------------------------ >8 ------------------------\ndropped\n",
        )
        .expect("write tc1843 edit message");
        let msg_file_s = msg_file.to_string_lossy().into_owned();
        let editor = path.join("noop-ed.sh");
        fs::write(&editor, "#!/bin/sh\nexit 0\n").expect("write noop editor");
        fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod editor");
        let editor_s = editor.to_string_lossy().into_owned();
        assert_cli_success(
            &run_libra_command_with_stdin_and_env(
                &[
                    "merge",
                    "--cleanup=scissors",
                    "-e",
                    "-F",
                    &msg_file_s,
                    "feature",
                ],
                path,
                "",
                &[("GIT_EDITOR", editor_s.as_str())],
            ),
            "merge --cleanup=scissors -e -F",
        );
        let raw_out = run_libra_command(&["cat-file", "commit", "HEAD"], path);
        assert_cli_success(&raw_out, "cat-file commit HEAD");
        let raw = String::from_utf8(raw_out.stdout).expect("utf8 commit");
        let (_, body) = raw.split_once("\n\n").expect("commit body");
        assert_eq!(
            body,
            "edited merge\n  ; ------------------------ >8 ------------------------\nkept\n"
        );
    }

    // 3. `merge --edit` with default cleanup honors `core.commentChar=;` (never hardcoding '#')
    //    and preserves trailing `\n`.
    #[cfg(unix)]
    {
        let repo = divergent_merge_repo();
        let path = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "core.commentChar", ";"], path),
            "set core.commentChar=;",
        );
        let editor = write_editor(
            path,
            "semi-editor.sh",
            "title\n# keep hash line\n; strip semi line\nbody\n",
        );
        assert_cli_success(
            &run_libra_command_with_stdin_and_env(
                &["merge", "--edit", "feature"],
                path,
                "",
                &[("GIT_EDITOR", editor.as_str())],
            ),
            "merge --edit with core.commentChar=;",
        );
        let raw_out = run_libra_command(&["cat-file", "commit", "HEAD"], path);
        assert_cli_success(&raw_out, "cat-file commit HEAD");
        let raw = String::from_utf8(raw_out.stdout).expect("utf8 commit");
        let (_, body) = raw.split_once("\n\n").expect("commit body");
        assert_eq!(body, "title\n# keep hash line\nbody\n");
    }

    // 4. Conflicted regular `merge` with `commit.cleanup=scissors` writes the
    //    4-line scissors block directly above `<cc> Conflicts:\n<cc>\t<path>` in `MERGE_MSG`.
    let repo = conflicted_merge_repo();
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "commit.cleanup", "scissors"], path),
        "set commit.cleanup=scissors",
    );
    assert_cli_success(
        &run_libra_command(&["config", "core.commentChar", ";"], path),
        "set core.commentChar=;",
    );
    let conflict = run_libra_command(&["merge", "feature"], path);
    assert_eq!(conflict.status.code(), Some(1), "expected merge conflict");
    let merge_msg = fs::read_to_string(path.join(".libra/MERGE_MSG")).expect("read MERGE_MSG");
    assert!(
        merge_msg.contains(
            "; ------------------------ >8 ------------------------\n\
             ; Do not modify or remove the line above.\n\
             ; Everything below it will be ignored.\n\
             ;\n\
             ; Conflicts:\n\
             ;\tshared.txt\n"
        ),
        "conflicted MERGE_MSG missing scissors cut-line block:\n{merge_msg}"
    );
}
