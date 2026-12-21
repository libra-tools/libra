//! Integration tests for `libra apply`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use serial_test::serial;
use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, configure_identity_via_cli, parse_cli_error_stderr, parse_json_stdout,
    run_libra_command, run_libra_command_with_env, run_libra_command_with_stdin,
};

fn init_repo() -> TempDir {
    let repo = tempdir().unwrap();
    assert!(run_libra_command(&["init"], repo.path()).status.success());
    repo
}

fn index_snapshot(root: &std::path::Path) -> Vec<u8> {
    let out = run_libra_command(&["ls-files", "-s"], root);
    assert_cli_success(&out, "ls-files -s");
    out.stdout
}

/// A clean single-file modification: change line 2 of `f.txt`.
const MODIFY_PATCH: &str = "\
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 a
-b
+B
 c
";

#[test]
fn apply_check_clean_modification_exits_0() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
    fs::write(repo.path().join("p.diff"), MODIFY_PATCH).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "clean patch should apply: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // --check must not modify the file.
    assert_eq!(
        fs::read_to_string(repo.path().join("f.txt")).unwrap(),
        "a\nb\nc\n"
    );
}

#[test]
fn apply_check_non_matching_context_exits_1() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "x\ny\nz\n").unwrap();
    fs::write(repo.path().join("p.diff"), MODIFY_PATCH).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(out.status.code(), Some(1), "a non-applying patch exits 1");
}

#[test]
fn apply_check_new_file_exits_0() {
    let repo = init_repo();
    let patch = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+hello\n+world\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "a new-file patch should apply: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn apply_check_multi_file_exits_0() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
    fs::write(repo.path().join("g.txt"), "1\n2\n3\n").unwrap();
    let patch =
        format!("{MODIFY_PATCH}--- a/g.txt\n+++ b/g.txt\n@@ -1,3 +1,3 @@\n 1\n-2\n+TWO\n 3\n");
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "a clean multi-file patch should apply: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn apply_check_respects_strip_p0() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
    // No a/ b/ prefixes; -p0 keeps the path as-is.
    let patch = "--- f.txt\n+++ f.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "-p0", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "-p0 patch should apply: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn apply_check_reads_stdin() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
    let out = run_libra_command_with_stdin(&["apply", "--check"], repo.path(), MODIFY_PATCH);
    assert_eq!(
        out.status.code(),
        Some(0),
        "patch from stdin should apply: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn apply_security_rejects_path_traversal() {
    let repo = init_repo();
    let patch = "--- a/x\n+++ b/../escape.txt\n@@ -0,0 +1,1 @@\n+x\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "`..` traversal must be rejected"
    );
}

#[test]
fn apply_security_rejects_noncanonical_alias_components() {
    let repo = init_repo();
    for (name, target) in [("double.diff", "b/dir//file"), ("dot.diff", "b/dir/./file")] {
        let patch = format!("--- /dev/null\n+++ {target}\n@@ -0,0 +1 @@\n+x\n");
        fs::write(repo.path().join(name), patch).unwrap();
        let out = run_libra_command(&["apply", "--check", name], repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "{target} must not alias a canonical worktree path: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn apply_security_rejects_libra_internal_path() {
    let repo = init_repo();
    let patch = "--- /dev/null\n+++ b/.libra/evil\n@@ -0,0 +1,1 @@\n+x\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "writing inside .libra must be rejected"
    );
}

#[test]
fn apply_security_rejects_absolute_path_after_strip() {
    let repo = init_repo();
    // An absolute target must be rejected even though -p1 would turn it relative.
    let patch = "--- a/x\n+++ /abs/evil.txt\n@@ -0,0 +1,1 @@\n+x\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "an absolute patch path must be rejected before stripping: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn apply_security_rejects_symlink_path_components() {
    use std::os::unix::fs::symlink;

    let repo = init_repo();
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("victim.txt"), "old\n").unwrap();
    symlink(outside.path(), repo.path().join("link")).unwrap();
    let patch = "--- a/link/victim.txt\n+++ b/link/victim.txt\n@@ -1 +1 @@\n-old\n+new\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();

    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("symlink patch path"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("victim.txt")).unwrap(),
        "old\n"
    );
}

#[test]
fn apply_check_clean_deletion_exits_0() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\n").unwrap();
    let patch = "--- a/f.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-a\n-b\n";
    fs::write(repo.path().join("p.diff"), patch).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "a clean full-file deletion should apply: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn apply_without_check_writes_the_patch() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
    fs::write(repo.path().join("p.diff"), MODIFY_PATCH).unwrap();
    let out = run_libra_command(&["apply", "p.diff"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("f.txt")).unwrap(),
        "a\nB\nc\n"
    );
}

#[test]
fn apply_check_malformed_patch_is_an_error() {
    let repo = init_repo();
    fs::write(repo.path().join("p.diff"), "this is not a patch\n").unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], repo.path());
    assert_eq!(out.status.code(), Some(128), "a malformed patch exits 128");
}

#[test]
fn apply_check_json_reports_result() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "a\nb\nc\n").unwrap();
    fs::write(repo.path().join("p.diff"), MODIFY_PATCH).unwrap();
    let out = run_libra_command(&["--json", "apply", "--check", "p.diff"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["applies"].as_bool(), Some(true));
    assert_eq!(json["data"]["files"][0].as_str(), Some("f.txt"));
}

#[test]
fn apply_outside_repository_is_an_error() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("p.diff"), MODIFY_PATCH).unwrap();
    let out = run_libra_command(&["apply", "--check", "p.diff"], dir.path());
    assert_eq!(out.status.code(), Some(128));
}

/// LG-03 (M-HUNK H7): `apply --check` accepts legacy non-canonical hunk headers.
#[test]
fn test_apply_check_accepts_legacy_hunk_headers() {
    let repo = init_repo();
    assert!(
        run_libra_command(&["config", "user.name", "T"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "t@e"], repo.path())
            .status
            .success()
    );
    fs::write(repo.path().join("f.txt"), "a\n").unwrap();
    assert!(
        run_libra_command(&["add", "f.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path())
            .status
            .success()
    );

    // Legacy form: explicit `,0`/`,1` counts on both sides.
    let legacy = "\
--- a/f.txt
+++ b/f.txt
@@ -1,0 +2,1 @@
+b
";
    let patch = repo.path().join("legacy.patch");
    fs::write(&patch, legacy).unwrap();
    let out = run_libra_command(&["apply", "--check", patch.to_str().unwrap()], repo.path());
    assert_cli_success(&out, "apply --check legacy header");
}

/// LG-11 (M-APPLY A1–A5): report modes, worktree application, reverse, and
/// atomic failure. Ports `t4106:15` and `t4102:38`.
#[test]
fn test_apply_worktree_and_reports_matrix() {
    let repo = init_repo();
    assert!(
        run_libra_command(&["config", "user.name", "T"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "t@e"], repo.path())
            .status
            .success()
    );
    fs::write(repo.path().join("a.txt"), "a\nb\n").unwrap();
    assert!(
        run_libra_command(&["add", "a.txt"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path())
            .status
            .success()
    );

    let patch = "\
diff --git a/a.txt b/a.txt
index 422c2b7..de98044 100644
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,3 @@
 a
 b
+c
";
    let patch_path = repo.path().join("p.patch");
    fs::write(&patch_path, patch).unwrap();
    let p = |args: &[&str]| run_libra_command(args, repo.path());

    // A1: `--stat` reports without touching the file (t4106:15 port).
    let stat = p(&["apply", "--stat", patch_path.to_str().unwrap()]);
    assert_cli_success(&stat, "apply --stat");
    assert_eq!(
        String::from_utf8_lossy(&stat.stdout),
        " a.txt |    1 +\n 1 file changed, 1 insertion(+)\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\n"
    );

    // A2: `--numstat` and `--summary` (new-file creation).
    let numstat = p(&["apply", "--numstat", patch_path.to_str().unwrap()]);
    assert_eq!(String::from_utf8_lossy(&numstat.stdout), "1\t0\ta.txt\n");
    let new_patch = "diff --git a/n.txt b/n.txt\nnew file mode 100644\nindex 0000000..422c2b7\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+x\n";
    let new_path = repo.path().join("new.patch");
    fs::write(&new_path, new_patch).unwrap();
    let summary = p(&["apply", "--summary", new_path.to_str().unwrap()]);
    assert_eq!(
        String::from_utf8_lossy(&summary.stdout),
        " create mode 100644 n.txt\n"
    );
    assert!(
        !repo.path().join("n.txt").exists(),
        "report modes never write"
    );

    // A3: default apply writes only the worktree; the index keeps HEAD's blob.
    let applied = p(&["apply", patch_path.to_str().unwrap()]);
    assert_cli_success(&applied, "apply");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\nc\n"
    );
    let status = p(&["status", "--short"]);
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(status_text.contains(" M a.txt"), "{status_text}");

    // A4: `-R` reverses the same patch (t4102:38 port).
    let reversed = p(&["apply", "-R", patch_path.to_str().unwrap()]);
    assert_cli_success(&reversed, "apply -R");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\n"
    );

    // A5: a multi-file patch whose second file does not apply writes nothing.
    let bad = "\
diff --git a/a.txt b/a.txt
index 422c2b7..de98044 100644
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,3 @@
 a
 b
+c
diff --git a/missing.txt b/missing.txt
--- a/missing.txt
+++ b/missing.txt
@@ -1 +1 @@
-nope
+yep
";
    let bad_path = repo.path().join("bad.patch");
    fs::write(&bad_path, bad).unwrap();
    let failed = p(&["apply", bad_path.to_str().unwrap()]);
    assert!(!failed.status.success(), "non-applying patch must fail");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\n",
        "atomic failure must not write the applying file"
    );
}

/// LG-12 (M-AIDX B1–B5): `--index`, `--cached`, and ordered path filters.
#[test]
fn test_apply_index_cached_and_filters_matrix() {
    let make_repo = || -> (tempfile::TempDir, String) {
        let repo = init_repo();
        let p = repo.path();
        assert!(
            run_libra_command(&["config", "user.name", "T"], p)
                .status
                .success()
        );
        assert!(
            run_libra_command(&["config", "user.email", "t@e"], p)
                .status
                .success()
        );
        fs::write(p.join("a.txt"), "a\nb\n").unwrap();
        assert!(run_libra_command(&["add", "a.txt"], p).status.success());
        assert!(
            run_libra_command(&["commit", "-m", "base", "--no-verify"], p)
                .status
                .success()
        );
        let patch = p.join("p.patch");
        fs::write(
            &patch,
            "diff --git a/a.txt b/a.txt\nindex 422c2b7..de98044 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,3 @@\n a\n b\n+c\n",
        )
        .unwrap();
        (repo, patch.to_str().unwrap().to_string())
    };
    let p = |repo: &tempfile::TempDir, args: &[&str]| run_libra_command(args, repo.path());

    // B1: `--index` stages both the index and the working tree.
    let (repo, patch) = make_repo();
    let out = p(&repo, &["apply", "--index", &patch]);
    assert_cli_success(&out, "apply --index");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\nc\n"
    );
    let status = String::from_utf8_lossy(&p(&repo, &["status", "--short"]).stdout).into_owned();
    assert!(status.contains("M  a.txt"), "{status}");

    // B2: a dirty worktree that does not match the index is refused before
    // any write.
    let (repo, patch) = make_repo();
    fs::write(repo.path().join("a.txt"), "dirty\n").unwrap();
    let mismatch = p(&repo, &["apply", "--index", &patch]);
    assert_eq!(mismatch.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&mismatch.stderr).contains("does not match index"),
        "{}",
        String::from_utf8_lossy(&mismatch.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "dirty\n"
    );

    // B3: `--cached` updates only the index.
    let (repo, patch) = make_repo();
    let cached = p(&repo, &["apply", "--cached", &patch]);
    assert_cli_success(&cached, "apply --cached");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\n"
    );
    let status = String::from_utf8_lossy(&p(&repo, &["status", "--short"]).stdout).into_owned();
    assert!(status.contains("MM a.txt"), "{status}");

    // B4: the first matching include/exclude rule decides.
    let (repo, patch) = make_repo();
    let excluded = p(&repo, &["apply", &patch, "--exclude=a.txt"]);
    assert_cli_success(&excluded, "apply --exclude");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\n"
    );
    let included = p(&repo, &["apply", "--include=a.txt", "--exclude=*", &patch]);
    assert_cli_success(&included, "apply --include then --exclude");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\nc\n"
    );
    let (repo, patch) = make_repo();
    let skipped = p(&repo, &["apply", "--exclude=*", "--include=a.txt", &patch]);
    assert_cli_success(&skipped, "apply --exclude then --include");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a\nb\n"
    );

    // B5: new-file, delete, and mode-change patches with `--index`.
    let (repo, _) = make_repo();
    let new_patch = repo.path().join("new.patch");
    fs::write(
        &new_patch,
        "diff --git a/n.txt b/n.txt\nnew file mode 100644\nindex 0000000..422c2b7\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+x\n",
    )
    .unwrap();
    assert_cli_success(
        &p(&repo, &["apply", "--index", new_patch.to_str().unwrap()]),
        "apply --index new file",
    );
    assert!(repo.path().join("n.txt").exists());
    let status = String::from_utf8_lossy(&p(&repo, &["status", "--short"]).stdout).into_owned();
    assert!(status.contains("A  n.txt"), "{status}");
    // Commit the new file so its later deletion is observable against HEAD.
    assert!(
        run_libra_command(&["commit", "-m", "add n", "--no-verify"], repo.path())
            .status
            .success()
    );

    let delete_patch = repo.path().join("del.patch");
    fs::write(
        &delete_patch,
        "diff --git a/n.txt b/n.txt\ndeleted file mode 100644\nindex 422c2b7..0000000\n--- a/n.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n",
    )
    .unwrap();
    assert_cli_success(
        &p(&repo, &["apply", "--index", delete_patch.to_str().unwrap()]),
        "apply --index delete",
    );
    assert!(!repo.path().join("n.txt").exists());
    let status = String::from_utf8_lossy(&p(&repo, &["status", "--short"]).stdout).into_owned();
    assert!(status.contains("D  n.txt"), "{status}");

    let mode_patch = repo.path().join("mode.patch");
    fs::write(
        &mode_patch,
        "diff --git a/a.txt b/a.txt\nold mode 100644\nnew mode 100755\n",
    )
    .unwrap();
    assert_cli_success(
        &p(&repo, &["apply", "--index", mode_patch.to_str().unwrap()]),
        "apply --index mode change",
    );
    let summary = p(&repo, &["diff", "--cached", "--summary"]);
    assert!(
        String::from_utf8_lossy(&summary.stdout).contains("mode change 100644 => 100755 a.txt"),
        "{}",
        String::from_utf8_lossy(&summary.stdout)
    );
}

/// LG-13 (M-A3W C1–C4): `--3way` clean merge, conflict, missing base, cached.
#[test]
fn test_apply_three_way_matrix() {
    let make_repo = || -> (tempfile::TempDir, String) {
        let repo = init_repo();
        let p = repo.path();
        assert!(
            run_libra_command(&["config", "user.name", "T"], p)
                .status
                .success()
        );
        assert!(
            run_libra_command(&["config", "user.email", "t@e"], p)
                .status
                .success()
        );
        fs::write(p.join("a.txt"), "1\n2\n3\n4\n5\n").unwrap();
        assert!(run_libra_command(&["add", "a.txt"], p).status.success());
        assert!(
            run_libra_command(&["commit", "-m", "base", "--no-verify"], p)
                .status
                .success()
        );
        fs::write(p.join("a.txt"), "1\n2\nTHREE\n4\n5\n").unwrap();
        let out = run_libra_command(&["diff"], p);
        let patch = p.join("p.patch");
        fs::write(&patch, &out.stdout).unwrap();
        fs::write(p.join("a.txt"), "1\n2\n3\n4\n5\n").unwrap();
        (repo, patch.to_str().unwrap().to_string())
    };
    let p = |repo: &tempfile::TempDir, args: &[&str]| run_libra_command(args, repo.path());

    // C1 (t4108:40 port): drift outside the changed line merges cleanly, is
    // staged, and reports Git's message.
    let (repo, patch) = make_repo();
    fs::write(repo.path().join("a.txt"), "1\n2\n3\n4\nFIVE\n").unwrap();
    let clean = p(&repo, &["apply", "--3way", &patch]);
    assert_cli_success(&clean, "apply --3way clean");
    assert!(
        String::from_utf8_lossy(&clean.stderr).contains("Applied patch to 'a.txt' cleanly."),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "1\n2\nTHREE\n4\nFIVE\n"
    );
    let status = String::from_utf8_lossy(&p(&repo, &["status", "--short"]).stdout).into_owned();
    assert!(status.contains("M  a.txt"), "{status}");

    // C2 (t4108:75 port): overlapping edits leave conflict markers and fail.
    let (repo, patch) = make_repo();
    fs::write(repo.path().join("a.txt"), "1\nTWO\n3\n4\n5\n").unwrap();
    let conflict = p(&repo, &["apply", "--3way", &patch]);
    assert!(!conflict.status.success(), "conflict must fail");
    let content = fs::read_to_string(repo.path().join("a.txt")).unwrap();
    assert!(content.contains("<<<<<<< ours"), "{content}");
    assert!(content.contains(">>>>>>> theirs"), "{content}");

    // C3: a patch whose recorded pre-image blob is absent fails without
    // writing.
    let (repo, _) = make_repo();
    let missing = repo.path().join("missing.patch");
    fs::write(
        &missing,
        "diff --git a/a.txt b/a.txt\nindex 1111111..2222222 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1,5 +1,5 @@\n 1\n 2\n-THREE\n+3\n 4\n 5\n",
    )
    .unwrap();
    let failed = p(&repo, &["apply", "--3way", missing.to_str().unwrap()]);
    assert!(!failed.status.success(), "missing base must fail");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "1\n2\n3\n4\n5\n"
    );

    // C4: `--3way --cached` stages the merged result without touching the
    // working tree.
    let (repo, patch) = make_repo();
    fs::write(repo.path().join("a.txt"), "1\n2\n3\n4\nFIVE\n").unwrap();
    let cached = p(&repo, &["apply", "--3way", "--cached", &patch]);
    assert_cli_success(&cached, "apply --3way --cached");
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "1\n2\n3\n4\nFIVE\n"
    );
    let status = String::from_utf8_lossy(&p(&repo, &["status", "--short"]).stdout).into_owned();
    assert!(status.contains("MM a.txt"), "{status}");
}

#[test]
#[serial(cwd)]
fn apply_numstat_t4012() {
    use std::fs;

    let temp = tempdir().unwrap();
    let root = temp.path();
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], root),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@t.io"], root),
        "email",
    );
    for file in ["a", "b", "c", "d"] {
        fs::write(root.join(file), format!("old-{file}\n")).unwrap();
    }
    assert_cli_success(
        &run_libra_command(&["add", "a", "b", "c", "d"], root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init"], root),
        "commit",
    );
    fs::write(root.join("a"), "new-a\n").unwrap();
    fs::write(root.join("b"), b"\0\x01binary-new\0").unwrap();
    fs::write(root.join("c"), "new-c\n").unwrap();
    fs::write(root.join("d"), b"\0\x02binary-new\0").unwrap();
    let diff = run_libra_command(&["diff", "--binary"], root);
    assert_cli_success(&diff, "diff --binary");
    let before = run_libra_command(&["status", "--porcelain"], root);
    let numstat = run_libra_command_with_stdin(
        &["apply", "--numstat"],
        root,
        &String::from_utf8_lossy(&diff.stdout),
    );
    assert_cli_success(&numstat, "apply --numstat");
    assert_eq!(
        String::from_utf8_lossy(&numstat.stdout),
        "1\t1\ta\n-\t-\tb\n1\t1\tc\n-\t-\td\n"
    );
    let after = run_libra_command(&["status", "--porcelain"], root);
    assert_eq!(before.stdout, after.stdout, "numstat must not apply");
    assert_eq!(fs::read(root.join("a")).unwrap(), b"new-a\n");

    for file in ["a", "b", "c", "d"] {
        fs::write(root.join(file), format!("old-{file}\n")).unwrap();
    }
    let apply = run_libra_command_with_stdin(
        &["apply", "--numstat", "--apply"],
        root,
        &String::from_utf8_lossy(&diff.stdout),
    );
    assert_cli_success(&apply, "apply --numstat --apply");
    assert!(
        String::from_utf8_lossy(&apply.stdout).starts_with("1\t1\ta\n-\t-\tb\n"),
        "{}",
        String::from_utf8_lossy(&apply.stdout)
    );
    assert_eq!(fs::read(root.join("a")).unwrap(), b"new-a\n");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"\0\x01binary-new\0");
}

#[test]
#[serial(cwd)]
fn apply_stat_summary_binary_stdin() {
    use std::fs;

    let temp = tempdir().unwrap();
    let root = temp.path();
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], root),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@t.io"], root),
        "email",
    );
    fs::write(root.join("a"), "old-a\nkeep-a\n").unwrap();
    fs::write(root.join("b"), b"\0\x01old-b\0").unwrap();
    fs::write(root.join("c"), "old-c\nkeep-c\n").unwrap();
    fs::write(root.join("d"), b"\0\x02old-d\0").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a", "b", "c", "d"], root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init"], root),
        "commit",
    );
    fs::write(root.join("a"), "new-a\nkeep-a\n").unwrap();
    fs::write(root.join("b"), b"\0\x01new-b\0").unwrap();
    fs::write(root.join("c"), "new-c\nkeep-c\n").unwrap();
    fs::write(root.join("d"), b"\0\x02new-d\0").unwrap();
    let diff = run_libra_command(&["diff", "--binary"], root);
    assert_cli_success(&diff, "diff --binary");
    let before = run_libra_command(&["status", "--porcelain"], root);
    let stat = run_libra_command_with_stdin(
        &["apply", "--stat", "--summary"],
        root,
        &String::from_utf8_lossy(&diff.stdout),
    );
    assert_cli_success(&stat, "apply --stat --summary");
    assert_eq!(
        String::from_utf8_lossy(&stat.stdout),
        " a |    2 +-\n b |  Bin\n c |    2 +-\n d |  Bin\n 4 files changed, 2 insertions(+), 2 deletions(-)\n"
    );
    let after = run_libra_command(&["status", "--porcelain"], root);
    assert_eq!(before.stdout, after.stdout, "stat/summary must not apply");

    fs::write(root.join("e"), "new-file\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-N", "e"], root), "intent add");
    let new_diff = run_libra_command(&["diff", "--binary", "--", "e"], root);
    assert_cli_success(&new_diff, "new file diff");
    fs::remove_file(root.join("e")).unwrap();
    let applied = run_libra_command_with_stdin(
        &["apply", "--summary", "--apply"],
        root,
        &String::from_utf8_lossy(&new_diff.stdout),
    );
    assert_cli_success(&applied, "apply summary --apply");
    assert_eq!(
        String::from_utf8_lossy(&applied.stdout),
        " create mode 100644 e\n"
    );
    assert_eq!(fs::read(root.join("e")).unwrap(), b"new-file\n");
}

#[test]
#[serial(cwd)]
fn apply_binary_flag_and_creation_roundtrip() {
    use std::fs;

    let source = tempdir().unwrap();
    let source_root = source.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], source_root),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], source_root),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@t.io"], source_root),
        "email",
    );
    let payload = b"\0\x01\x02binary-\xff-payload\0";
    fs::write(source_root.join("binary"), payload).unwrap();
    assert_cli_success(&run_libra_command(&["add", "binary"], source_root), "add");
    let patch = run_libra_command(&["diff", "--cached", "--binary"], source_root);
    assert_cli_success(&patch, "diff --cached --binary");
    let patch_text = String::from_utf8_lossy(&patch.stdout).to_string();
    assert!(patch_text.contains("GIT binary patch"), "{patch_text}");

    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "target init",
    );
    let applied = run_libra_command_with_stdin(&["apply", "--binary"], target.path(), &patch_text);
    assert_cli_success(&applied, "apply --binary");
    assert_eq!(fs::read(target.path().join("binary")).unwrap(), payload);

    let target2 = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target2.path()),
        "target2 init",
    );
    let check_binary = run_libra_command_with_stdin(
        &["apply", "--check", "--binary"],
        target2.path(),
        &patch_text,
    );
    assert_cli_success(&check_binary, "apply --check --binary");
    let check_plain =
        run_libra_command_with_stdin(&["apply", "--check"], target2.path(), &patch_text);
    assert_cli_success(&check_plain, "apply --check");
    assert_eq!(check_binary.stdout, check_plain.stdout);
    assert_eq!(check_binary.stderr, check_plain.stderr);
    assert!(!target2.path().join("binary").exists());
}

#[test]
#[serial(cwd)]
fn apply_full_index_binary_without_payload() {
    use std::fs;

    let temp = tempdir().unwrap();
    let root = temp.path();
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], root),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@t.io"], root),
        "email",
    );
    let post = b"\0\x01full-index-post\0";
    fs::write(root.join("binary"), post).unwrap();
    let stored = run_libra_command(&["hash-object", "-w", "binary"], root);
    assert_cli_success(&stored, "hash post");
    let post_oid = String::from_utf8_lossy(&stored.stdout).trim().to_string();
    let pre = b"\0\x01full-index-pre\0";
    fs::write(root.join("binary"), pre).unwrap();
    let pre_hash = run_libra_command(&["hash-object", "binary"], root);
    assert_cli_success(&pre_hash, "hash pre");
    let pre_oid = String::from_utf8_lossy(&pre_hash.stdout).trim().to_string();
    let patch = format!(
        "diff --git a/binary b/binary\nindex {pre_oid}..{post_oid} 100644\nBinary files a/binary and b/binary differ\n"
    );
    let applied = run_libra_command_with_stdin(&["apply"], root, &patch);
    assert_cli_success(&applied, "apply full index binary");
    assert_eq!(fs::read(root.join("binary")).unwrap(), post);

    fs::write(root.join("binary"), b"wrong preimage").unwrap();
    let rejected = run_libra_command_with_stdin(&["apply"], root, &patch);
    assert!(!rejected.status.success(), "mismatched preimage rejected");
    assert_eq!(fs::read(root.join("binary")).unwrap(), b"wrong preimage");
}

#[test]
fn apply_threeway_binary_fallback() {
    let v1: &[u8] = b"v1\0\n";
    let v2: &[u8] = b"v2\0\n";
    let v3: &[u8] = b"v3\0\n";

    let configure_repo = |root: &std::path::Path| {
        assert_cli_success(
            &run_libra_command(&["init", "--vault=false"], root),
            "init repo",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Tester"], root),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "tester@example.com"], root),
            "config user.email",
        );
    };

    // Helper repo to produce the payloadless `--full-index` v1 -> v2 patch and record OIDs.
    let helper = tempdir().expect("helper repo");
    let hp = helper.path();
    configure_repo(hp);
    fs::write(hp.join("bin.png"), v1).unwrap();
    assert_cli_success(&run_libra_command(&["add", "bin.png"], hp), "helper add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], hp),
        "helper commit v1",
    );
    let v1_oid =
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "bin.png"], hp).stdout)
            .trim()
            .to_string();

    fs::write(hp.join("bin.png"), v2).unwrap();
    let v2_oid =
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "bin.png"], hp).stdout)
            .trim()
            .to_string();
    let diff_out = run_libra_command(&["diff", "--full-index"], hp);
    assert_cli_success(&diff_out, "helper diff --full-index");
    let bin_diff = String::from_utf8(diff_out.stdout).expect("utf-8 diff");
    assert!(
        bin_diff.contains("Binary files")
            && bin_diff.contains(&format!("index {v1_oid}..{v2_oid}")),
        "unexpected full-index binary diff:\n{bin_diff}"
    );

    fs::write(hp.join("bin.png"), v3).unwrap();
    let v3_oid =
        String::from_utf8_lossy(&run_libra_command(&["hash-object", "bin.png"], hp).stdout)
            .trim()
            .to_string();

    // AC1 + AC2 + AC3: both pre (v1) and post (v2) blobs exist, target is v3.
    let conflict_repo = tempdir().expect("conflict repo");
    let cp = conflict_repo.path();
    configure_repo(cp);
    fs::write(cp.join("bin.png"), v1).unwrap();
    assert_cli_success(&run_libra_command(&["add", "bin.png"], cp), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], cp),
        "commit v1",
    );
    // Preload v2 blob into the object store.
    fs::write(cp.join("bin.png"), v2).unwrap();
    let h2 = run_libra_command(&["hash-object", "-w", "bin.png"], cp);
    assert_cli_success(&h2, "hash-object -w v2");
    assert_eq!(String::from_utf8_lossy(&h2.stdout).trim(), v2_oid);
    // Set worktree and index to v3 (ours).
    fs::write(cp.join("bin.png"), v3).unwrap();
    assert_cli_success(&run_libra_command(&["add", "bin.png"], cp), "stage v3");
    fs::write(cp.join("bin.diff"), &bin_diff).unwrap();

    let conflict = run_libra_command(&["apply", "--3way", "--index", "bin.diff"], cp);
    assert!(
        !conflict.status.success(),
        "AC1: binary three-way conflict must exit non-zero"
    );
    let conflict_stderr = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        conflict_stderr.contains("bin.png")
            && conflict_stderr.to_ascii_lowercase().contains("conflict"),
        "AC1: stderr must report conflict in bin.png, got: {conflict_stderr}"
    );

    // AC2: index has exactly 3 lines for bin.png: stage 1=v1, stage 2=v3, stage 3=v2.
    let ls = run_libra_command(&["ls-files", "-s", "bin.png"], cp);
    assert_cli_success(&ls, "AC2 ls-files -s bin.png");
    let ls_lines: Vec<String> = String::from_utf8_lossy(&ls.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        ls_lines.len(),
        3,
        "AC2 expected 3 stages, got: {ls_lines:?}"
    );
    let stages: Vec<(String, String)> = ls_lines
        .iter()
        .map(|line| {
            let mut parts = line.split_whitespace();
            let _mode = parts.next().unwrap();
            let oid = parts.next().unwrap().to_string();
            let stage = parts.next().unwrap().to_string();
            (stage, oid)
        })
        .collect();
    assert_eq!(
        stages,
        vec![
            ("1".to_string(), v1_oid.clone()),
            ("2".to_string(), v3_oid.clone()),
            ("3".to_string(), v2_oid.clone()),
        ],
        "AC2 stages mismatch: {ls_lines:?}"
    );

    // AC3: worktree keeps ours (v3).
    assert_eq!(
        fs::read(cp.join("bin.png")).unwrap(),
        v3,
        "AC3: worktree file must remain ours (v3)"
    );

    // AC4 + AC6: missing pre blob (v1) -> rejected with zero worktree/index mutations.
    let missing_pre_repo = tempdir().expect("missing pre repo");
    let mp = missing_pre_repo.path();
    configure_repo(mp);
    fs::write(mp.join("bin.png"), v3).unwrap();
    assert_cli_success(&run_libra_command(&["add", "bin.png"], mp), "add v3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v3", "--no-verify"], mp),
        "commit v3",
    );
    // Preload v2 only; v1 is absent from the object store.
    fs::write(mp.join("tmp_v2"), v2).unwrap();
    assert_cli_success(
        &run_libra_command(&["hash-object", "-w", "tmp_v2"], mp),
        "hash-object -w v2",
    );
    fs::remove_file(mp.join("tmp_v2")).unwrap();
    fs::write(mp.join("bin.diff"), &bin_diff).unwrap();

    let pre_worktree_before = fs::read(mp.join("bin.png")).unwrap();
    let pre_index_before = run_libra_command(&["ls-files", "-s"], mp).stdout;
    let missing_pre = run_libra_command(&["apply", "--3way", "--index", "bin.diff"], mp);
    assert!(
        !missing_pre.status.success(),
        "AC4: missing preimage blob must fail"
    );
    assert_eq!(
        fs::read(mp.join("bin.png")).unwrap(),
        pre_worktree_before,
        "AC6: worktree must be unchanged after missing-pre refusal"
    );
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], mp).stdout,
        pre_index_before,
        "AC6: index must be unchanged after missing-pre refusal"
    );

    // AC5 + AC6: missing post blob (v2) -> rejected with zero worktree/index mutations.
    let missing_post_repo = tempdir().expect("missing post repo");
    let mq = missing_post_repo.path();
    configure_repo(mq);
    fs::write(mq.join("bin.png"), v1).unwrap();
    assert_cli_success(&run_libra_command(&["add", "bin.png"], mq), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], mq),
        "commit v1",
    );
    fs::write(mq.join("bin.png"), v3).unwrap();
    assert_cli_success(&run_libra_command(&["add", "bin.png"], mq), "stage v3");
    fs::write(mq.join("bin.diff"), &bin_diff).unwrap();

    let post_worktree_before = fs::read(mq.join("bin.png")).unwrap();
    let post_index_before = run_libra_command(&["ls-files", "-s"], mq).stdout;
    let missing_post = run_libra_command(&["apply", "--3way", "--index", "bin.diff"], mq);
    assert!(
        !missing_post.status.success(),
        "AC5: missing postimage blob must fail"
    );
    assert_eq!(
        fs::read(mq.join("bin.png")).unwrap(),
        post_worktree_before,
        "AC6: worktree must be unchanged after missing-post refusal"
    );
    assert_eq!(
        run_libra_command(&["ls-files", "-s"], mq).stdout,
        post_index_before,
        "AC6: index must be unchanged after missing-post refusal"
    );
}

/// I1041-06: `src/command/apply.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn apply_routes_index_publish() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], p),
        "email",
    );

    std::fs::write(p.join("a.txt"), "one\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );

    let patch_path = p.join("change.diff");
    std::fs::write(
        &patch_path,
        "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1,2 @@\n one\n+two\n",
    )
    .expect("write diff");

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };
    let before = read_epoch();

    assert_cli_success(
        &run_libra_command(&["apply", "--index", patch_path.to_str().expect("utf8")], p),
        "apply --index",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "apply --index must bump index-tx epoch (before={before}, after={after})"
    );
}

// =========================================================================
// AP-01 (`--directory` normalization and leading `..` escape rejection)
// =========================================================================

fn ap01_setup_repo_and_patch() -> (tempfile::TempDir, std::path::PathBuf) {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    let target_dir = p.join("some/sub");
    std::fs::create_dir_all(&target_dir).expect("create some/sub");
    std::fs::write(target_dir.join("file.txt"), "hello\n").expect("write target file");
    let patch_path = p.join("ap01.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "diff --git a/file.txt b/file.txt\n",
            "--- a/file.txt\n",
            "+++ b/file.txt\n",
            "@@ -1 +1,2 @@\n",
            " hello\n",
            "+world\n",
        ),
    )
    .expect("write patch");
    (repo, patch_path)
}

fn ap01_assert_normalizes_to_some_sub(dir_arg: &str) {
    let (repo, patch_path) = ap01_setup_repo_and_patch();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "apply",
            "--directory",
            dir_arg,
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, &format!("apply --directory={dir_arg}"));
    let content = std::fs::read_to_string(p.join("some/sub/file.txt")).expect("read patched file");
    assert_eq!(content, "hello\nworld\n", "--directory={dir_arg} target");
}

/// AP-01 AC1: `some/sub/` normalizes to `some/sub`.
#[test]
fn ap01_trailing_slash() {
    ap01_assert_normalizes_to_some_sub("some/sub/");
}

/// AP-01 AC2: `./some/sub` normalizes to `some/sub`.
#[test]
fn ap01_leading_dot() {
    ap01_assert_normalizes_to_some_sub("./some/sub");
}

/// AP-01 AC3: `some//sub` normalizes to `some/sub`.
#[test]
fn ap01_double_slash() {
    ap01_assert_normalizes_to_some_sub("some//sub");
}

/// AP-01 AC4: `some/./sub` normalizes to `some/sub`.
#[test]
fn ap01_internal_dot() {
    ap01_assert_normalizes_to_some_sub("some/./sub");
}

/// AP-01 AC5: `some/../some/sub` normalizes to `some/sub`.
#[test]
fn ap01_internal_parent() {
    ap01_assert_normalizes_to_some_sub("some/../some/sub");
}

/// AP-01 AC6: leading `../` exits non-zero and leaves the worktree untouched.
#[test]
fn ap01_leading_parent_rejected() {
    let (repo, patch_path) = ap01_setup_repo_and_patch();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "apply",
            "--directory=../escape",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert!(
        !out.status.success(),
        "AC6 --directory=../escape must exit non-zero"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("some/sub/file.txt")).expect("read file"),
        "hello\n",
        "AC6 worktree file must remain untouched"
    );
    assert!(
        !p.parent().expect("parent").join("escape").exists(),
        "AC6 must not create escaped directory outside worktree"
    );
}

/// AP-01 AC7: leading `../` refusal stderr contains `unable to normalize directory`.
#[test]
fn ap01_leading_parent_message() {
    let (repo, patch_path) = ap01_setup_repo_and_patch();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "apply",
            "--directory=../escape",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert!(
        !out.status.success(),
        "AC7 --directory=../escape must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unable to normalize directory"),
        "AC7 expected `unable to normalize directory` in stderr, got: {stderr}"
    );
}

// =========================================================================
// AP-02: traditional `---`/`+++` old/new target selection & `/dev/null`
// =========================================================================

/// AP-02 AC1: when stripped shorter `old` is a prefix of stripped `new`,
/// traditional unified diff selects `old`.
#[test]
fn ap02_traditional_prefix_prefers_old() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("foo"), "hello\n").expect("write foo");
    let patch_path = p.join("prefix.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "--- a/foo\n",
            "+++ b/foo.new\n",
            "@@ -1 +1,2 @@\n",
            " hello\n",
            "+world\n",
        ),
    )
    .expect("write patch");

    let out = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
    assert_cli_success(&out, "AC1 apply traditional prefix patch");
    assert_eq!(
        std::fs::read_to_string(p.join("foo")).expect("read foo"),
        "hello\nworld\n",
        "AC1 must patch `foo` (the shorter old prefix)"
    );
    assert!(!p.join("foo.new").exists(), "AC1 must not create `foo.new`");
}

/// AP-02 AC2: when neither stripped name makes `old` a shorter prefix of `new`,
/// traditional unified diff selects the resolved `new` path.
#[test]
fn ap02_traditional_non_prefix_uses_new() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "hello\n").expect("write new.txt");
    let patch_path = p.join("non-prefix.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "--- a/old.txt\n",
            "+++ b/new.txt\n",
            "@@ -1 +1,2 @@\n",
            " hello\n",
            "+world\n",
        ),
    )
    .expect("write patch");

    let out = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
    assert_cli_success(&out, "AC2 apply traditional non-prefix patch");
    assert_eq!(
        std::fs::read_to_string(p.join("new.txt")).expect("read new.txt"),
        "hello\nworld\n",
        "AC2 must patch `new.txt`"
    );
    assert!(
        !p.join("old.txt").exists(),
        "AC2 must not touch or create `old.txt`"
    );
}

/// AP-02 AC3: when `new` lacks enough path components to strip under `-p<n>`
/// while `old` strips cleanly, fall back to `old`.
#[test]
fn ap02_traditional_fallback_old_on_short_new() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("sub")).expect("create sub/");
    std::fs::write(p.join("sub/file.txt"), "hello\n").expect("write sub/file.txt");
    let patch_path = p.join("short-new.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "--- a/sub/file.txt\n",
            "+++ file.txt\n",
            "@@ -1 +1,2 @@\n",
            " hello\n",
            "+world\n",
        ),
    )
    .expect("write patch");

    let out = run_libra_command(
        &["apply", "-p1", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert_cli_success(&out, "AC3 apply traditional fallback to old");
    assert_eq!(
        std::fs::read_to_string(p.join("sub/file.txt")).expect("read sub/file.txt"),
        "hello\nworld\n",
        "AC3 must fall back to stripped old path `sub/file.txt`"
    );
}

/// AP-02 AC4: traditional `--- /dev/null` creates the target file and
/// `+++ /dev/null` deletes the target file.
#[test]
fn ap02_traditional_dev_null_create_delete() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("obsolete.txt"), "bye\n").expect("write obsolete.txt");

    let create_patch = p.join("create.patch");
    std::fs::write(
        &create_patch,
        concat!(
            "--- /dev/null\n",
            "+++ b/created.txt\n",
            "@@ -0,0 +1,2 @@\n",
            "+line1\n",
            "+line2\n",
        ),
    )
    .expect("write create patch");

    let delete_patch = p.join("delete.patch");
    std::fs::write(
        &delete_patch,
        concat!(
            "--- a/obsolete.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-bye\n",
        ),
    )
    .expect("write delete patch");

    let out_create = run_libra_command(&["apply", create_patch.to_str().expect("utf8 create")], p);
    assert_cli_success(&out_create, "AC4 traditional --- /dev/null create");
    assert_eq!(
        std::fs::read_to_string(p.join("created.txt")).expect("read created.txt"),
        "line1\nline2\n"
    );

    let out_delete = run_libra_command(&["apply", delete_patch.to_str().expect("utf8 delete")], p);
    assert_cli_success(&out_delete, "AC4 traditional +++ /dev/null delete");
    assert!(
        !p.join("obsolete.txt").exists(),
        "AC4 +++ /dev/null must remove obsolete.txt"
    );
}

/// AP-02 AC5: `--stat` and `--check` select the traditional target strictly by
/// syntax without probing the worktree to guess between `old` and `new`.
#[test]
fn ap02_traditional_no_worktree_probe() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    // Only `foo.new` exists on disk; `foo` does NOT exist. Syntax still
    // selects `foo` because `foo` is a shorter prefix of `foo.new`.
    std::fs::write(p.join("foo.new"), "hello\n").expect("write foo.new");
    let patch_path = p.join("probe.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "--- a/foo\n",
            "+++ b/foo.new\n",
            "@@ -1 +1,2 @@\n",
            " hello\n",
            "+world\n",
        ),
    )
    .expect("write probe.patch");
    let patch_arg = patch_path.to_str().expect("utf8 patch path");

    let stat_out = run_libra_command(&["apply", "--stat", patch_arg], p);
    assert_cli_success(&stat_out, "AC5 --stat");
    let stat_stdout = String::from_utf8_lossy(&stat_out.stdout);
    assert!(
        stat_stdout.contains(" foo ") && !stat_stdout.contains("foo.new"),
        "AC5 --stat must report syntax-selected `foo`, not worktree `foo.new`: {stat_stdout}"
    );

    let check_out = run_libra_command(&["apply", "--check", patch_arg], p);
    assert!(
        !check_out.status.success(),
        "AC5 --check must fail because `foo` is missing rather than probing `foo.new`"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("foo.new")).expect("read foo.new"),
        "hello\n",
        "AC5 --check must not modify worktree"
    );
}

/// AP-02 AC6: selected traditional targets containing `../` or `.libra/` are
/// still rejected with zero worktree writes.
#[test]
fn ap02_traditional_escape_rejected() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();

    // Parent-traversal escape via prefix-selected old path (`../evil` prefix of `../evil.new`).
    let traversal_patch = p.join("escape-parent.patch");
    std::fs::write(
        &traversal_patch,
        concat!(
            "--- a/../evil\n",
            "+++ b/../evil.new\n",
            "@@ -0,0 +1 @@\n",
            "+bad\n",
        ),
    )
    .expect("write traversal patch");
    let out_parent = run_libra_command(&["apply", traversal_patch.to_str().expect("utf8 path")], p);
    assert!(
        !out_parent.status.success(),
        "AC6 `../` traditional target must be rejected"
    );
    assert!(
        !p.parent().expect("parent").join("evil").exists(),
        "AC6 must write zero files outside worktree"
    );

    // Internal `.libra/` metadata target via `--- /dev/null` creation.
    let internal_patch = p.join("escape-libra.patch");
    std::fs::write(
        &internal_patch,
        concat!(
            "--- /dev/null\n",
            "+++ b/.libra/pwned\n",
            "@@ -0,0 +1 @@\n",
            "+bad\n",
        ),
    )
    .expect("write internal patch");
    let out_internal =
        run_libra_command(&["apply", internal_patch.to_str().expect("utf8 path")], p);
    assert!(
        !out_internal.status.success(),
        "AC6 `.libra/` traditional target must be rejected"
    );
    assert!(
        !p.join(".libra/pwned").exists(),
        "AC6 must write zero files into `.libra/`"
    );
}

// =========================================================================
// AP-03 (quoted-prefix target resolution, issues/546)
// =========================================================================

/// AP-03 AC1: `"a/"sub/file1` and `"b/"sub/file1` resolve to `sub/file1` under
/// `-p1` and apply cleanly in both traditional and `diff --git` patches.
#[test]
fn ap03_quoted_prefix_apply() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("sub")).expect("create sub/");
    std::fs::write(p.join("sub/file1"), "old line\n").expect("write sub/file1");

    let trad_patch = p.join("quoted-trad.patch");
    std::fs::write(
        &trad_patch,
        concat!(
            "--- \"a/\"sub/file1\n",
            "+++ \"b/\"sub/file1\n",
            "@@ -1 +1 @@\n",
            "-old line\n",
            "+new line\n",
        ),
    )
    .expect("write quoted trad patch");
    let trad_arg = trad_patch.to_str().expect("utf8 patch path");

    let stat_out = run_libra_command(&["apply", "--stat", trad_arg], p);
    assert_cli_success(&stat_out, "AP-03 AC1 --stat");
    let stat_stdout = String::from_utf8_lossy(&stat_out.stdout);
    assert!(
        stat_stdout.contains("sub/file1"),
        "AP-03 AC1 --stat must report sub/file1: {stat_stdout}"
    );

    let apply_out = run_libra_command(&["apply", "-p1", trad_arg], p);
    assert_cli_success(&apply_out, "AP-03 AC1 apply traditional quoted-prefix");
    assert_eq!(
        std::fs::read_to_string(p.join("sub/file1")).expect("read sub/file1"),
        "new line\n"
    );

    // Also verify `diff --git` with quoted `"a/"` / `"b/"` prefixes.
    let git_patch = p.join("quoted-git.patch");
    std::fs::write(
        &git_patch,
        concat!(
            "diff --git \"a/\"sub/file1 \"b/\"sub/file1\n",
            "--- \"a/\"sub/file1\n",
            "+++ \"b/\"sub/file1\n",
            "@@ -1 +1 @@\n",
            "-new line\n",
            "+git line\n",
        ),
    )
    .expect("write quoted git patch");
    let git_out = run_libra_command(&["apply", git_patch.to_str().expect("utf8 path")], p);
    assert_cli_success(&git_out, "AP-03 AC1 apply diff --git quoted-prefix");
    assert_eq!(
        std::fs::read_to_string(p.join("sub/file1")).expect("read sub/file1 after git patch"),
        "git line\n"
    );
}

/// AP-03 AC2: quoted creation (`--- /dev/null`, `+++ "b/"sub/file1`) creates
/// the target file.
#[test]
fn ap03_quoted_prefix_create() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    let patch_path = p.join("quoted-create.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "--- /dev/null\n",
            "+++ \"b/\"sub/file1\n",
            "@@ -0,0 +1 @@\n",
            "+created via quoted prefix\n",
        ),
    )
    .expect("write create patch");

    let out = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
    assert_cli_success(&out, "AP-03 AC2 quoted create");
    assert_eq!(
        std::fs::read_to_string(p.join("sub/file1")).expect("read created sub/file1"),
        "created via quoted prefix\n"
    );
}

/// AP-03 AC3: quoted deletion (`--- "a/"sub/file1`, `+++ /dev/null`) deletes
/// the target file.
#[test]
fn ap03_quoted_prefix_delete() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("sub")).expect("create sub/");
    std::fs::write(p.join("sub/file1"), "goodbye\n").expect("write sub/file1");

    let patch_path = p.join("quoted-delete.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "--- \"a/\"sub/file1\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-goodbye\n",
        ),
    )
    .expect("write delete patch");

    let out = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
    assert_cli_success(&out, "AP-03 AC3 quoted delete");
    assert!(
        !p.join("sub/file1").exists(),
        "AP-03 AC3 sub/file1 must be deleted"
    );
}

/// AP-03 AC4: quoted paths containing `../` or `.libra/` are rejected with zero
/// worktree writes.
#[test]
fn ap03_quoted_prefix_escape_rejected() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();

    let escape_parent = p.join("quoted-escape-parent.patch");
    std::fs::write(
        &escape_parent,
        concat!(
            "--- /dev/null\n",
            "+++ \"b/\"../escape-quoted\n",
            "@@ -0,0 +1 @@\n",
            "+bad\n",
        ),
    )
    .expect("write parent escape patch");
    let out_parent = run_libra_command(&["apply", escape_parent.to_str().expect("utf8 path")], p);
    assert!(
        !out_parent.status.success(),
        "AP-03 AC4 `../` quoted path must be rejected"
    );
    assert!(
        !p.parent().expect("parent").join("escape-quoted").exists(),
        "AP-03 AC4 must write zero files outside worktree"
    );

    let escape_libra = p.join("quoted-escape-libra.patch");
    std::fs::write(
        &escape_libra,
        concat!(
            "--- /dev/null\n",
            "+++ \"b/\".libra/quoted-pwn\n",
            "@@ -0,0 +1 @@\n",
            "+bad\n",
        ),
    )
    .expect("write .libra escape patch");
    let out_libra = run_libra_command(&["apply", escape_libra.to_str().expect("utf8 path")], p);
    assert!(
        !out_libra.status.success(),
        "AP-03 AC4 `.libra/` quoted path must be rejected"
    );
    assert!(
        !p.join(".libra/quoted-pwn").exists(),
        "AP-03 AC4 must write zero files into `.libra/`"
    );
}

/// AP-03 AC5: unclosed or malformed quoted headers fail with exit 128 and write
/// zero files.
#[test]
fn ap03_quoted_prefix_malformed_rejected() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("sub")).expect("create sub/");
    std::fs::write(p.join("sub/file1"), "untouched\n").expect("write sub/file1");

    for (name, content) in [
        (
            "unclosed.patch",
            "--- \"a/sub/file1\n+++ \"b/\"sub/file1\n@@ -1 +1 @@\n-untouched\n+changed\n",
        ),
        (
            "stray-quote.patch",
            "--- \"a/\"sub\"file1\n+++ \"b/\"sub/file1\n@@ -1 +1 @@\n-untouched\n+changed\n",
        ),
        (
            "empty-quote.patch",
            "--- \"\"sub/file1\n+++ \"b/\"sub/file1\n@@ -1 +1 @@\n-untouched\n+changed\n",
        ),
    ] {
        let patch_path = p.join(name);
        std::fs::write(&patch_path, content).expect("write malformed patch");
        let out = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "AP-03 AC5 {name} must exit 128, got {:?}, stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(p.join("sub/file1")).expect("read sub/file1"),
            "untouched\n",
            "AP-03 AC5 {name} must write zero files"
        );
    }
}

// ---------------------------------------------------------------------------
// AP-04 (issues/546.md): SVN `@@ +1 0,0 @@` empty-delete metadata projection
// ---------------------------------------------------------------------------

/// AP-04 AC1: SVN-style empty deletion patches carrying `@@ +1 0,0 @@` apply
/// cleanly and remove the empty target file (both `diff --git` and traditional
/// SVN forms).
#[test]
fn ap04_svn_empty_delete_apply() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();

    // 1. `svn diff --git` form with `deleted file mode` and `@@ +1 0,0 @@`.
    std::fs::write(p.join("empty-git"), b"").expect("write empty-git");
    let git_patch = p.join("svn-git.patch");
    std::fs::write(
        &git_patch,
        concat!(
            "diff --git a/empty-git b/empty-git\n",
            "deleted file mode 100644\n",
            "--- a/empty-git\n",
            "+++ /dev/null\n",
            "@@ +1 0,0 @@\n",
        ),
    )
    .expect("write svn-git.patch");
    let out = run_libra_command(&["apply", git_patch.to_str().expect("utf8 path")], p);
    assert!(
        out.status.success(),
        "AP-04 AC1 svn diff --git empty delete failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !p.join("empty-git").exists(),
        "AP-04 AC1 empty-git must be deleted"
    );

    // 2. Traditional SVN form (`--- a/empty-trad` / `+++ /dev/null` / `@@ +1 0,0 @@`).
    std::fs::write(p.join("empty-trad"), b"").expect("write empty-trad");
    let trad_patch = p.join("svn-trad.patch");
    std::fs::write(
        &trad_patch,
        concat!("--- a/empty-trad\n", "+++ /dev/null\n", "@@ +1 0,0 @@\n",),
    )
    .expect("write svn-trad.patch");
    let out2 = run_libra_command(&["apply", trad_patch.to_str().expect("utf8 path")], p);
    assert!(
        out2.status.success(),
        "AP-04 AC1 traditional SVN empty delete failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(
        !p.join("empty-trad").exists(),
        "AP-04 AC1 empty-trad must be deleted"
    );

    // 3. `Index:` + `(revision 1)` / `(nonexistent)` SVN form with `-p0`.
    std::fs::write(p.join("empty-idx"), b"").expect("write empty-idx");
    let idx_patch = p.join("svn-idx.patch");
    std::fs::write(
        &idx_patch,
        concat!(
            "Index: empty-idx\n",
            "===================================================================\n",
            "--- empty-idx\t(revision 1)\n",
            "+++ empty-idx\t(nonexistent)\n",
            "@@ +1 0,0 @@\n",
        ),
    )
    .expect("write svn-idx.patch");
    let out3 = run_libra_command(&["apply", "-p0", idx_patch.to_str().expect("utf8 path")], p);
    assert!(
        out3.status.success(),
        "AP-04 AC1 Index/nonexistent SVN empty delete failed: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    assert!(
        !p.join("empty-idx").exists(),
        "AP-04 AC1 empty-idx must be deleted"
    );
}

/// AP-04 AC2: `--check` validates SVN empty deletion patches cleanly without
/// removing or modifying the working tree file.
#[test]
fn ap04_svn_empty_delete_check() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("empty"), b"").expect("write empty");

    let patch_path = p.join("svn-check.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "diff --git a/empty b/empty\n",
            "deleted file mode 100644\n",
            "--- a/empty\n",
            "+++ /dev/null\n",
            "@@ +1 0,0 @@\n",
        ),
    )
    .expect("write svn-check.patch");

    let out = run_libra_command(
        &["apply", "--check", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert!(
        out.status.success(),
        "AP-04 AC2 --check must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        p.join("empty").exists(),
        "AP-04 AC2 --check must not delete the working tree file"
    );
    assert_eq!(
        std::fs::read(p.join("empty")).expect("read empty"),
        b"",
        "AP-04 AC2 --check must leave file contents untouched"
    );
}

/// AP-04 AC3: `--stat` and `--numstat` report SVN empty deletion sections
/// cleanly with zero insertions/deletions and without mutating the worktree.
#[test]
fn ap04_svn_empty_delete_stat() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("empty"), b"").expect("write empty");

    let patch_path = p.join("svn-stat.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "diff --git a/empty b/empty\n",
            "deleted file mode 100644\n",
            "--- a/empty\n",
            "+++ /dev/null\n",
            "@@ +1 0,0 @@\n",
        ),
    )
    .expect("write svn-stat.patch");

    let stat_out = run_libra_command(
        &["apply", "--stat", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert!(
        stat_out.status.success(),
        "AP-04 AC3 --stat failed: {}",
        String::from_utf8_lossy(&stat_out.stderr)
    );
    let stat_text = String::from_utf8_lossy(&stat_out.stdout);
    assert!(
        stat_text.contains("empty") && stat_text.contains("|") && stat_text.contains("0"),
        "AP-04 AC3 expected empty | 0 in --stat output, got:\n{stat_text}"
    );
    assert!(
        stat_text.contains("1 file changed"),
        "AP-04 AC3 expected '1 file changed' in --stat output, got:\n{stat_text}"
    );

    let numstat_out = run_libra_command(
        &[
            "apply",
            "--numstat",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert!(
        numstat_out.status.success(),
        "AP-04 AC3 --numstat failed: {}",
        String::from_utf8_lossy(&numstat_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&numstat_out.stdout),
        "0\t0\tempty\n",
        "AP-04 AC3 expected 0\\t0\\tempty in --numstat output"
    );
    assert!(
        p.join("empty").exists(),
        "AP-04 AC3 --stat/--numstat must not delete the file"
    );
}

/// AP-04 AC4: `@@ +1 0,0 @@` carrying non-empty body lines, lacking deletion
/// headers, or targeting a non-empty file fails non-zero with zero writes.
#[test]
fn ap04_svn_malformed_body_rejected() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("empty"), b"").expect("write empty");
    std::fs::write(p.join("nonempty"), b"keep me\n").expect("write nonempty");

    let bad_patches: &[(&str, &str)] = &[
        (
            "bad-minus-body.patch",
            concat!(
                "diff --git a/empty b/empty\n",
                "deleted file mode 100644\n",
                "--- a/empty\n",
                "+++ /dev/null\n",
                "@@ +1 0,0 @@\n",
                "-unexpected removal\n",
            ),
        ),
        (
            "bad-plus-body.patch",
            concat!(
                "--- a/empty\n",
                "+++ /dev/null\n",
                "@@ +1 0,0 @@\n",
                "+unexpected addition\n",
            ),
        ),
        (
            "bad-context-body.patch",
            concat!(
                "diff --git a/empty b/empty\n",
                "deleted file mode 100644\n",
                "--- a/empty\n",
                "+++ /dev/null\n",
                "@@ +1 0,0 @@\n",
                " unexpected context\n",
            ),
        ),
        (
            "bad-no-delete-header.patch",
            concat!("--- a/empty\n", "+++ b/empty\n", "@@ +1 0,0 @@\n",),
        ),
        (
            "bad-nonempty-target.patch",
            concat!(
                "diff --git a/nonempty b/nonempty\n",
                "deleted file mode 100644\n",
                "--- a/nonempty\n",
                "+++ /dev/null\n",
                "@@ +1 0,0 @@\n",
            ),
        ),
    ];

    for (name, body) in bad_patches {
        let patch_path = p.join(name);
        std::fs::write(&patch_path, body).expect("write malformed patch");
        for flags in [&["apply"][..], &["apply", "--check"][..]] {
            let mut cmd = flags.to_vec();
            cmd.push(patch_path.to_str().expect("utf8 path"));
            let out = run_libra_command(&cmd, p);
            assert!(
                !out.status.success(),
                "AP-04 AC4 {name} ({flags:?}) must exit non-zero"
            );
        }
        assert!(
            p.join("empty").exists(),
            "AP-04 AC4 {name} must not delete 'empty'"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("nonempty")).expect("read nonempty"),
            "keep me\n",
            "AP-04 AC4 {name} must not modify or delete 'nonempty'"
        );
    }

    // Also verify `--stat` rejects malformed body (non-zero, no misleading stat).
    let bad_stat_patch = p.join("bad-minus-body.patch");
    let stat_out = run_libra_command(
        &[
            "apply",
            "--stat",
            bad_stat_patch.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert!(
        !stat_out.status.success(),
        "AP-04 AC4 --stat must reject malformed SVN body"
    );
    assert!(
        stat_out.stdout.is_empty(),
        "AP-04 AC4 --stat must not print misleading stats on malformed SVN body"
    );
}

// =========================================================================
// AP-08 (issues/546.md): post-strip `--directory` projection
// =========================================================================

fn ap08_setup_p3_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    let dir = p.join("some/sub/dir");
    std::fs::create_dir_all(&dir).expect("create some/sub/dir");
    std::fs::write(dir.join("file"), "before\n").expect("write target file");
    assert_cli_success(&run_libra_command(&["add", "some/sub/dir/file"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "track target", "--no-verify"], p),
        "commit",
    );

    let patch_path = p.join("ap08.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "diff --git a/one/two/dir/file b/one/two/dir/file\n",
            "--- a/one/two/dir/file\n",
            "+++ b/one/two/dir/file\n",
            "@@ -1 +1 @@\n",
            "-before\n",
            "+after\n",
        ),
    )
    .expect("write ap08.patch");
    (repo, patch_path)
}

/// AP-08 AC1: `--directory=some/sub -p3 --index` strips `-p3` first and writes
/// the final working-tree target `some/sub/dir/file`.
#[test]
fn ap08_directory_p3_worktree() {
    let (repo, patch_path) = ap08_setup_p3_repo();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "apply",
            "--directory=some/sub",
            "-p3",
            "--index",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-08 AC1 apply --directory=some/sub -p3 --index");
    assert_eq!(
        std::fs::read_to_string(p.join("some/sub/dir/file")).expect("read patched target"),
        "after\n"
    );
    assert!(
        !p.join("one").exists(),
        "AP-08 AC1 must not leave pre-strip directory components"
    );
}

/// AP-08 AC2: `--directory=some/sub -p3 --index` stages the identical final
/// target content into the index.
#[test]
fn ap08_directory_p3_index() {
    let (repo, patch_path) = ap08_setup_p3_repo();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "apply",
            "--directory=some/sub",
            "-p3",
            "--index",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-08 AC2 apply --directory=some/sub -p3 --index");

    let diff_cached = run_libra_command(&["diff", "--cached", "--", "some/sub/dir/file"], p);
    assert_cli_success(&diff_cached, "diff --cached");
    let diff_text = String::from_utf8_lossy(&diff_cached.stdout);
    assert!(
        diff_text.contains("-before") && diff_text.contains("+after"),
        "AP-08 AC2 expected staged diff for some/sub/dir/file, got:\n{diff_text}"
    );
    let diff_wt = run_libra_command(&["diff", "--", "some/sub/dir/file"], p);
    assert_cli_success(&diff_wt, "diff worktree vs index");
    assert!(
        diff_wt.stdout.is_empty(),
        "AP-08 AC2 index must match worktree for some/sub/dir/file, got:\n{}",
        String::from_utf8_lossy(&diff_wt.stdout)
    );
}

/// AP-08 AC3: `--check` uses the same post-strip `--directory` projection,
/// validates cleanly, and leaves the working tree untouched.
#[test]
fn ap08_directory_p3_check() {
    let (repo, patch_path) = ap08_setup_p3_repo();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "apply",
            "--check",
            "--directory=some/sub",
            "-p3",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-08 AC3 apply --check --directory=some/sub -p3");
    assert_eq!(
        std::fs::read_to_string(p.join("some/sub/dir/file")).expect("read target after check"),
        "before\n",
        "AP-08 AC3 --check must not modify the working tree"
    );
}

/// AP-08 AC5: leading `../` directory escape and post-strip `..` target escape
/// are rejected with zero writes under the new projection.
#[test]
fn ap08_directory_escape_rejected() {
    let (repo, patch_path) = ap08_setup_p3_repo();
    let p = repo.path();

    let out = run_libra_command(
        &[
            "apply",
            "--directory=../escape",
            "-p3",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "AP-08 AC5 leading ../ directory must exit 128"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unable to normalize directory"),
        "AP-08 AC5 stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join("some/sub/dir/file")).expect("read untouched file"),
        "before\n"
    );
    assert!(!p.parent().expect("parent").join("escape").exists());

    // Also verify a patch whose post-strip path contains `..` is still rejected
    // even when projected under a valid `--directory=some/sub`.
    let sneaky = p.join("sneaky.patch");
    std::fs::write(
        &sneaky,
        concat!(
            "--- /dev/null\n",
            "+++ b/one/two/../../escape.txt\n",
            "@@ -0,0 +1 @@\n",
            "+evil\n",
        ),
    )
    .expect("write sneaky.patch");
    let out2 = run_libra_command(
        &[
            "apply",
            "--directory=some/sub",
            "-p3",
            sneaky.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_eq!(
        out2.status.code(),
        Some(128),
        "AP-08 AC5 post-strip .. escape must exit 128"
    );
    assert!(!p.join("escape.txt").exists());
    assert!(!p.join("some/escape.txt").exists());
}

// =========================================================================
// AP-12 (issues/546.md): reject pure-context no-op fragments without --recount
// =========================================================================

const PURE_CONTEXT_NOOP_PATCH: &str = "\
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 a
 b
 c
";

/// AP-12 AC1: without `--recount`, `--check` rejects a pure-context no-op
/// fragment with a non-zero exit code.
#[test]
fn ap12_noop_check_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("noop.patch");
    fs::write(&patch_path, PURE_CONTEXT_NOOP_PATCH).expect("write noop.patch");

    let out = run_libra_command(
        &["apply", "--check", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert!(
        !out.status.success(),
        "AP-12 AC1 --check must reject pure-context no-op without --recount"
    );
    assert_eq!(out.status.code(), Some(128));
}

/// AP-12 AC2: without `--recount`, `--stat` rejects a pure-context no-op
/// fragment and prints no misleading success statistics.
#[test]
fn ap12_noop_stat_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("noop.patch");
    fs::write(&patch_path, PURE_CONTEXT_NOOP_PATCH).expect("write noop.patch");

    let out = run_libra_command(
        &["apply", "--stat", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert!(
        !out.status.success(),
        "AP-12 AC2 --stat must reject pure-context no-op without --recount"
    );
    assert!(
        out.stdout.is_empty(),
        "AP-12 AC2 --stat must not print success statistics, got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// AP-12 AC3: without `--recount`, default `apply` rejects a pure-context
/// no-op fragment with zero writes.
#[test]
fn ap12_noop_apply_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("noop.patch");
    fs::write(&patch_path, PURE_CONTEXT_NOOP_PATCH).expect("write noop.patch");

    let out = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
    assert!(
        !out.status.success(),
        "AP-12 AC3 default apply must reject pure-context no-op without --recount"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nb\nc\n"
    );
}

/// AP-12 AC4: normal hunks containing `+`/`-` lines continue to pass `--check`,
/// `--stat`, and default apply.
#[test]
fn ap12_non_empty_hunk_still_succeeds() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("mod.patch");
    fs::write(&patch_path, MODIFY_PATCH).expect("write mod.patch");

    let check = run_libra_command(
        &["apply", "--check", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert_cli_success(&check, "AP-12 AC4 --check");

    let stat = run_libra_command(
        &["apply", "--stat", patch_path.to_str().expect("utf8 path")],
        p,
    );
    assert_cli_success(&stat, "AP-12 AC4 --stat");
    assert!(
        String::from_utf8_lossy(&stat.stdout).contains("1 file changed"),
        "AP-12 AC4 stat output"
    );

    let applied = run_libra_command(&["apply", patch_path.to_str().expect("utf8 path")], p);
    assert_cli_success(&applied, "AP-12 AC4 apply");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nB\nc\n"
    );
}

// =========================================================================
// AP-11 (issues/546.md): `--apply` overrides `--check`
// =========================================================================

/// AP-11 AC1: `libra apply --stat --check --apply` prints stat, writes the
/// working tree, and exits 0.
#[test]
fn ap11_stat_check_apply_writes() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("p.patch");
    fs::write(&patch_path, MODIFY_PATCH).expect("write patch");

    let out = run_libra_command(
        &[
            "apply",
            "--stat",
            "--check",
            "--apply",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-11 AC1 --stat --check --apply");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("f.txt") && stdout.contains("1 file changed"),
        "AP-11 AC1 expected stat output, got:\n{stdout}"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "a\nB\nc\n"
    );
}

/// AP-11 AC2: `libra apply --check --apply` writes the working tree and exits 0.
#[test]
fn ap11_check_apply_writes() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("p.patch");
    fs::write(&patch_path, MODIFY_PATCH).expect("write patch");

    let out = run_libra_command(
        &[
            "apply",
            "--check",
            "--apply",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-11 AC2 --check --apply");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "a\nB\nc\n"
    );
}

/// AP-11 AC3: `libra apply --numstat --check --apply` prints numstat, writes
/// the working tree, and exits 0.
#[test]
fn ap11_numstat_check_apply_writes() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("p.patch");
    fs::write(&patch_path, MODIFY_PATCH).expect("write patch");

    let out = run_libra_command(
        &[
            "apply",
            "--numstat",
            "--check",
            "--apply",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-11 AC3 --numstat --check --apply");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\t1\tf.txt\n");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "a\nB\nc\n"
    );
}

/// AP-11 AC4: `libra apply --stat --apply` on a non-applicable hunk exits
/// non-zero with zero working-tree writes.
#[test]
fn ap11_stat_apply_failure_no_write() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "x\ny\nz\n").expect("write f.txt");
    let patch_path = p.join("p.patch");
    fs::write(&patch_path, MODIFY_PATCH).expect("write patch");

    let out = run_libra_command(
        &[
            "apply",
            "--stat",
            "--apply",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert!(
        !out.status.success(),
        "AP-11 AC4 non-applicable --stat --apply must exit non-zero"
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "x\ny\nz\n",
        "AP-11 AC4 must write zero files"
    );
}

/// AP-11 AC5: `libra apply --stat --check` (without `--apply`) prints stat,
/// validates, and does NOT write to the working tree.
#[test]
fn ap11_stat_check_without_apply_no_write() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("p.patch");
    fs::write(&patch_path, MODIFY_PATCH).expect("write patch");

    let out = run_libra_command(
        &[
            "apply",
            "--stat",
            "--check",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-11 AC5 --stat --check");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("1 file changed"),
        "AP-11 AC5 expected stat output"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "a\nb\nc\n",
        "AP-11 AC5 --stat --check without --apply must not modify working tree"
    );
}

// =========================================================================
// AP-06 (issues/546.md): `--recount` actual hunk line recounting
// =========================================================================

/// AP-06 AC1: `--recount` accepts patches with inaccurate `@@` line counts
/// (both overcounted and undercounted) and applies them cleanly.
#[test]
fn ap06_recount_inaccurate_counts_apply() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let overcount = p.join("over.patch");
    fs::write(
        &overcount,
        "--- a/f.txt\n+++ b/f.txt\n@@ -1,99 +1,99 @@\n a\n-b\n+B\n c\n",
    )
    .expect("write over.patch");

    let out = run_libra_command(
        &["apply", "--recount", overcount.to_str().expect("utf8 path")],
        p,
    );
    assert_cli_success(&out, "AP-06 AC1 --recount overcount");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nB\nc\n"
    );

    let undercount = p.join("under.patch");
    fs::write(
        &undercount,
        "--- a/f.txt\n+++ b/f.txt\n@@ -1,1 +1,1 @@\n a\n-B\n+FINAL\n c\n",
    )
    .expect("write under.patch");
    let out2 = run_libra_command(
        &[
            "apply",
            "--recount",
            undercount.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out2, "AP-06 AC1 --recount undercount");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nFINAL\nc\n"
    );
}

/// AP-06 AC2: `--recount --check` accepts a pure-context no-op patch whose
/// context matches the working tree (pinned `t4136:20-42`).
#[test]
fn ap06_recount_check_matching_noop() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    let patch_path = p.join("noop.patch");
    fs::write(&patch_path, PURE_CONTEXT_NOOP_PATCH).expect("write noop.patch");

    let out = run_libra_command(
        &[
            "apply",
            "--recount",
            "--check",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&out, "AP-06 AC2 --recount --check matching no-op");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nb\nc\n"
    );
}

/// AP-06 AC3: `--recount --check` rejects a pure-context no-op patch whose
/// context does NOT match the working tree.
#[test]
fn ap06_recount_check_mismatch_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nDIFFERENT\nc\n").expect("write f.txt");
    let patch_path = p.join("noop.patch");
    fs::write(&patch_path, PURE_CONTEXT_NOOP_PATCH).expect("write noop.patch");

    let out = run_libra_command(
        &[
            "apply",
            "--recount",
            "--check",
            patch_path.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "AP-06 AC3 mismatched pure-context no-op must exit 1"
    );
}

/// AP-06 AC4: `--recount --stat` and `--recount --stat --apply` report and
/// apply patches with inaccurate hunk counts and matching no-op fragments.
#[test]
fn ap06_recount_stat_and_apply() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");

    let bad_count = p.join("bad-count.patch");
    fs::write(
        &bad_count,
        "--- a/f.txt\n+++ b/f.txt\n@@ -1,42 +1,42 @@\n a\n-b\n+B\n c\n",
    )
    .expect("write bad-count.patch");

    let stat_only = run_libra_command(
        &[
            "apply",
            "--recount",
            "--stat",
            bad_count.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&stat_only, "AP-06 AC4 --recount --stat");
    let stat_text = String::from_utf8_lossy(&stat_only.stdout);
    assert!(
        stat_text.contains("f.txt")
            && stat_text.contains("1 insertion(+)")
            && stat_text.contains("1 deletion(-)"),
        "AP-06 AC4 stat output:\n{stat_text}"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nb\nc\n",
        "AP-06 AC4 --recount --stat must not write"
    );

    let stat_apply = run_libra_command(
        &[
            "apply",
            "--recount",
            "--stat",
            "--apply",
            bad_count.to_str().expect("utf8 path"),
        ],
        p,
    );
    assert_cli_success(&stat_apply, "AP-06 AC4 --recount --stat --apply");
    assert!(
        String::from_utf8_lossy(&stat_apply.stdout).contains("1 file changed"),
        "AP-06 AC4 --recount --stat --apply stat output"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read"),
        "a\nB\nc\n"
    );
}

/// AP-06 AC5: `--recount` still rejects `../` and `.libra/` escape paths with
/// zero writes.
#[test]
fn ap06_recount_escape_rejected() {
    let repo = init_repo();
    let p = repo.path();

    for (name, target) in [
        ("escape-parent.patch", "b/../escape.txt"),
        ("escape-libra.patch", "b/.libra/evil"),
    ] {
        let patch_path = p.join(name);
        fs::write(
            &patch_path,
            format!("--- /dev/null\n+++ {target}\n@@ -0,0 +1,99 @@\n+evil\n"),
        )
        .expect("write escape patch");
        let out = run_libra_command(
            &[
                "apply",
                "--recount",
                patch_path.to_str().expect("utf8 path"),
            ],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(128),
            "AP-06 AC5 {name} must exit 128"
        );
    }
    assert!(!p.parent().expect("parent").join("escape.txt").exists());
    assert!(!p.join(".libra/evil").exists());
}

/// AP-06 AC6: `--recount` rejects truncated or malformed hunks non-zero with
/// zero writes.
#[test]
fn ap06_recount_malformed_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");

    let bad_patches: &[(&str, &str)] = &[
        (
            "unclosed-header.patch",
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3\n a\n-b\n+B\n c\n",
        ),
        (
            "non-numeric-range.patch",
            "--- a/f.txt\n+++ b/f.txt\n@@ -x,y +1,3 @@\n a\n-b\n+B\n c\n",
        ),
        (
            "truncated-empty.patch",
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n",
        ),
        (
            "unexpected-body-line.patch",
            "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n a\nGARBAGE\n c\n",
        ),
    ];

    for (name, body) in bad_patches {
        let patch_path = p.join(name);
        fs::write(&patch_path, body).expect("write malformed patch");
        let out = run_libra_command(
            &[
                "apply",
                "--recount",
                patch_path.to_str().expect("utf8 path"),
            ],
            p,
        );
        assert!(
            !out.status.success(),
            "AP-06 AC6 {name} must fail non-zero under --recount"
        );
        assert_eq!(
            fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
            "a\nb\nc\n",
            "AP-06 AC6 {name} must leave f.txt untouched"
        );
    }
}

// =========================================================================
// AP-07 (issues/546.md): `--allow-binary-replacement` compatibility switch
// =========================================================================

const AP07_B85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn ap07_binary_hunk(kind: &str, payload: &[u8]) -> String {
    use std::io::Write as _;

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(payload).expect("deflate payload");
    let deflated = encoder.finish().expect("finish deflate");

    let mut out = format!("GIT binary patch\n{kind} {}\n", payload.len());
    for chunk in deflated.chunks(52) {
        let len_char = if chunk.len() <= 26 {
            (b'A' + chunk.len() as u8 - 1) as char
        } else {
            (b'a' + chunk.len() as u8 - 27) as char
        };
        out.push(len_char);
        for group in chunk.chunks(4) {
            let mut buf = [0u8; 4];
            buf[..group.len()].copy_from_slice(group);
            let mut acc = u32::from_be_bytes(buf);
            let mut chars = [0u8; 5];
            for slot in (0..5).rev() {
                chars[slot] = AP07_B85[(acc % 85) as usize];
                acc /= 85;
            }
            out.push_str(std::str::from_utf8(&chars).expect("ascii"));
        }
        out.push('\n');
    }
    out.push('\n');
    out
}

fn ap07_delta_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn ap07_git_delta(base: &[u8], copy_len: usize, tail: &[u8]) -> Vec<u8> {
    let mut delta = Vec::new();
    ap07_delta_varint(base.len() as u64, &mut delta);
    ap07_delta_varint((copy_len + tail.len()) as u64, &mut delta);
    assert!(copy_len > 0 && copy_len < 256);
    delta.push(0x80 | 0x10);
    delta.push(copy_len as u8);
    for chunk in tail.chunks(127) {
        delta.push(chunk.len() as u8);
        delta.extend_from_slice(chunk);
    }
    delta
}

/// AP-07 AC1: `--allow-binary-replacement` accepts and applies a valid literal
/// binary patch.
#[test]
fn ap07_binary_replacement_literal_apply() {
    let repo = init_repo();
    let p = repo.path();
    let payload: Vec<u8> = b"\x00\x01\x02literal-bin-\xff\xfe\x00".to_vec();
    let patch = format!(
        "diff --git a/bin.dat b/bin.dat\n\
         new file mode 100644\n\
         {}",
        ap07_binary_hunk("literal", &payload)
    );
    let out = run_libra_command_with_stdin(&["apply", "--allow-binary-replacement"], p, &patch);
    assert_cli_success(&out, "AP-07 AC1 --allow-binary-replacement literal");
    assert_eq!(fs::read(p.join("bin.dat")).expect("read bin.dat"), payload);
}

/// AP-07 AC2: `--allow-binary-replacement` applies a valid delta binary patch
/// when the recorded preimage matches the current file.
#[test]
fn ap07_binary_replacement_delta_apply() {
    let repo = init_repo();
    let p = repo.path();
    let base: Vec<u8> = (0u8..64).collect();
    fs::write(p.join("bin.dat"), &base).expect("write base");
    let hash_out = run_libra_command(&["hash-object", "bin.dat"], p);
    assert_cli_success(&hash_out, "hash-object base");
    let pre_oid = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();

    let tail = b"\x00TAIL\xff";
    let delta = ap07_git_delta(&base, 32, tail);
    let patch = format!(
        "diff --git a/bin.dat b/bin.dat\n\
         index {pre_oid}..1111111111111111111111111111111111111111 100644\n\
         {}",
        ap07_binary_hunk("delta", &delta)
    );
    let out = run_libra_command_with_stdin(&["apply", "--allow-binary-replacement"], p, &patch);
    assert_cli_success(&out, "AP-07 AC2 --allow-binary-replacement delta");

    let mut expected = base[..32].to_vec();
    expected.extend_from_slice(tail);
    assert_eq!(fs::read(p.join("bin.dat")).expect("read bin.dat"), expected);
}

/// AP-07 AC3: `--allow-binary-replacement` rejects a delta binary patch whose
/// preimage does not match the current file and leaves zero writes.
#[test]
fn ap07_binary_replacement_preimage_mismatch() {
    let repo = init_repo();
    let p = repo.path();
    let current: Vec<u8> = (10u8..74).collect();
    fs::write(p.join("bin.dat"), &current).expect("write current");

    let stale_base: Vec<u8> = (0u8..64).collect();
    let delta = ap07_git_delta(&stale_base, 32, b"NEW");
    let patch = format!(
        "diff --git a/bin.dat b/bin.dat\n\
         index deadbeefdeadbeefdeadbeefdeadbeefdeadbeef..1111111111111111111111111111111111111111 100644\n\
         {}",
        ap07_binary_hunk("delta", &delta)
    );
    let out = run_libra_command_with_stdin(&["apply", "--allow-binary-replacement"], p, &patch);
    assert!(
        !out.status.success(),
        "AP-07 AC3 preimage mismatch must exit non-zero"
    );
    assert_eq!(fs::read(p.join("bin.dat")).expect("read bin.dat"), current);
}

/// AP-07 AC4: `--allow-binary-replacement` rejects malformed or length-mismatched
/// binary hunks with exit 128 and zero writes.
#[test]
fn ap07_binary_replacement_malformed_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("bin.dat"), b"original").expect("write original");

    let declared_mismatch =
        ap07_binary_hunk("literal", b"short").replace("literal 5", "literal 99");
    let bad_patches: &[(&str, String)] = &[
        (
            "length-mismatch",
            format!("diff --git a/bin.dat b/bin.dat\n{declared_mismatch}"),
        ),
        (
            "corrupt-base85",
            "diff --git a/bin.dat b/bin.dat\nGIT binary patch\nliteral 4\nA!!!!\n\n".to_string(),
        ),
    ];

    for (name, patch) in bad_patches {
        let out = run_libra_command_with_stdin(&["apply", "--allow-binary-replacement"], p, patch);
        assert_eq!(
            out.status.code(),
            Some(128),
            "AP-07 AC4 {name} must exit 128, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(p.join("bin.dat")).expect("read bin.dat"),
            b"original",
            "AP-07 AC4 {name} must write zero bytes"
        );
    }
}

/// AP-07 AC5: `--allow-binary-replacement` still rejects `../` and `.libra/`
/// escape paths with zero writes.
#[test]
fn ap07_binary_replacement_escape_rejected() {
    let repo = init_repo();
    let p = repo.path();
    let hunk = ap07_binary_hunk("literal", b"\x00evil\x00");

    for (name, header) in [
        (
            "parent-escape",
            "diff --git a/../escape.bin b/../escape.bin\nnew file mode 100644\n",
        ),
        (
            "libra-escape",
            "diff --git a/.libra/evil.bin b/.libra/evil.bin\nnew file mode 100644\n",
        ),
    ] {
        let patch = format!("{header}{hunk}");
        let out = run_libra_command_with_stdin(&["apply", "--allow-binary-replacement"], p, &patch);
        assert_eq!(
            out.status.code(),
            Some(128),
            "AP-07 AC5 {name} must exit 128"
        );
    }
    assert!(!p.parent().expect("parent").join("escape.bin").exists());
    assert!(!p.join(".libra/evil.bin").exists());
}

// =========================================================================
// Codex R1 Regression Tests: symlink ancestor escape, cumulative binary
// memory budget, CRLF preservation under --recount, format-patch signatures
// =========================================================================

#[cfg(unix)]
#[test]
fn apply_security_rejects_multisection_symlink_ancestor_escape() {
    let repo = init_repo();
    let p = repo.path();
    let outside = tempdir().expect("outside tempdir");
    let outside_str = outside.path().to_str().expect("utf8 outside path");

    // (a) Section 1 creates symlink `a -> outside`, Section 2 writes `a/evil`.
    let forward_patch = format!(
        "diff --git a/a b/a\n\
         new file mode 120000\n\
         --- /dev/null\n\
         +++ b/a\n\
         @@ -0,0 +1 @@\n\
         +{outside_str}\n\
         \\ No newline at end of file\n\
         diff --git a/a/evil b/a/evil\n\
         new file mode 100644\n\
         --- /dev/null\n\
         +++ b/a/evil\n\
         @@ -0,0 +1 @@\n\
         +pwned\n"
    );

    for args in [
        &["apply"][..],
        &["apply", "--check"][..],
        &["apply", "--cached"][..],
        &["apply", "--index"][..],
    ] {
        let out = run_libra_command_with_stdin(args, p, &forward_patch);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must reject symlink-then-descendant patch, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!p.join("a").exists() && p.join("a").symlink_metadata().is_err());
        assert!(!outside.path().join("evil").exists());
    }

    // (b) Reverse order: Section 1 creates `a/child`, Section 2 creates symlink `a -> outside`.
    let reverse_patch = format!(
        "diff --git a/a/child b/a/child\n\
         new file mode 100644\n\
         --- /dev/null\n\
         +++ b/a/child\n\
         @@ -0,0 +1 @@\n\
         +hello\n\
         diff --git a/a b/a\n\
         new file mode 120000\n\
         --- /dev/null\n\
         +++ b/a\n\
         @@ -0,0 +1 @@\n\
         +{outside_str}\n\
         \\ No newline at end of file\n"
    );
    let out_rev = run_libra_command_with_stdin(&["apply"], p, &reverse_patch);
    assert_eq!(
        out_rev.status.code(),
        Some(128),
        "reverse descendant-then-symlink patch must exit 128, stderr: {}",
        String::from_utf8_lossy(&out_rev.stderr)
    );
    assert!(!p.join("a").exists() && p.join("a").symlink_metadata().is_err());
    assert!(!p.join("a/child").exists());
    assert!(!outside.path().join("child").exists());

    // (c) Regular file vs directory D/F collision across sections (both orders).
    let df_patch = concat!(
        "diff --git a/df b/df\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/df\n",
        "@@ -0,0 +1 @@\n",
        "+file\n",
        "diff --git a/df/sub b/df/sub\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/df/sub\n",
        "@@ -0,0 +1 @@\n",
        "+child\n",
    );
    let out_df = run_libra_command_with_stdin(&["apply"], p, df_patch);
    assert_eq!(
        out_df.status.code(),
        Some(128),
        "file/directory collision across sections must exit 128, stderr: {}",
        String::from_utf8_lossy(&out_df.stderr)
    );
    assert!(!p.join("df").exists());
}

#[cfg(unix)]
#[test]
fn apply_security_existing_symlink_parent_never_followed_on_apply_delete_chmod() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = init_repo();
    let p = repo.path();
    let outside = tempdir().expect("outside tempdir");
    let victim = outside.path().join("victim.txt");
    fs::write(&victim, "safe\n").expect("write victim");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).expect("chmod victim");
    symlink(outside.path(), p.join("link")).expect("create symlink parent");

    let modify_patch = "diff --git a/link/victim.txt b/link/victim.txt\n--- a/link/victim.txt\n+++ b/link/victim.txt\n@@ -1 +1 @@\n-safe\n+pwned\n";
    let delete_patch = "diff --git a/link/victim.txt b/link/victim.txt\ndeleted file mode 100644\n--- a/link/victim.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-safe\n";
    let chmod_patch =
        "diff --git a/link/victim.txt b/link/victim.txt\nold mode 100644\nnew mode 100755\n";

    for (label, args, patch) in [
        ("modify", &["apply"][..], modify_patch),
        ("modify --index", &["apply", "--index"][..], modify_patch),
        ("delete", &["apply"][..], delete_patch),
        ("chmod", &["apply"][..], chmod_patch),
    ] {
        let out = run_libra_command_with_stdin(args, p, patch);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{label} through existing symlink parent must exit 128, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read_to_string(&victim).expect("read victim"), "safe\n");
        assert_eq!(
            fs::symlink_metadata(&victim)
                .expect("stat victim")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }
}

#[test]
fn apply_security_rejects_multi_hunk_binary_cumulative_memory_bomb() {
    let repo = init_repo();
    let p = repo.path();

    // 5 x 16 MiB = 80 MiB of zero-filled literal payloads: each individual hunk
    // is well below the 64 MiB single-hunk cap and the compressed patch is only
    // ~100 KiB, but the cumulative inflated output exceeds the 64 MiB budget.
    let zeros_16m = vec![0u8; 16 * 1024 * 1024];
    let hunk = ap07_binary_hunk("literal", &zeros_16m);
    let mut patch = String::with_capacity(hunk.len() * 5 + 512);
    for i in 0..5 {
        patch.push_str(&format!(
            "diff --git a/bomb{i}.bin b/bomb{i}.bin\nnew file mode 100644\n{hunk}"
        ));
    }
    assert!(
        patch.len() < 1024 * 1024,
        "compressed multi-hunk patch should remain compact (<1 MiB), got {} bytes",
        patch.len()
    );

    for args in [
        &["apply"][..],
        &["apply", "--check"][..],
        &["apply", "--allow-binary-replacement"][..],
    ] {
        let out = run_libra_command_with_stdin(args, p, &patch);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{args:?} must reject multi-hunk binary bomb with exit 128, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("64 MiB limit"),
            "{args:?} expected cumulative limit error, got: {stderr}"
        );
        for i in 0..5 {
            assert!(
                !p.join(format!("bomb{i}.bin")).exists(),
                "{args:?} must write zero files on budget rejection"
            );
        }
    }
}

#[test]
fn apply_recount_preserves_crlf_line_endings() {
    let repo = init_repo();
    let p = repo.path();

    // (a) Full CRLF patch with intentionally wrong hunk header counts.
    fs::write(p.join("crlf.txt"), b"a\r\nb\r\nc\r\n").expect("write crlf.txt");
    let crlf_patch =
        "--- a/crlf.txt\r\n+++ b/crlf.txt\r\n@@ -1,99 +1,99 @@\r\n a\r\n-b\r\n+B\r\n c\r\n";
    let out = run_libra_command_with_stdin(&["apply", "--recount"], p, crlf_patch);
    assert_cli_success(&out, "apply --recount CRLF");
    assert_eq!(
        fs::read(p.join("crlf.txt")).expect("read crlf.txt"),
        b"a\r\nB\r\nc\r\n",
        "apply --recount must preserve exact CRLF bytes"
    );

    // (b) Git-style CRLF diff with `\ No newline at end of file` and wrong counts.
    fs::write(p.join("crlf_noeol.txt"), b"a\r\nb").expect("write crlf_noeol.txt");
    let noeol_patch = "diff --git a/crlf_noeol.txt b/crlf_noeol.txt\n\
                       --- a/crlf_noeol.txt\n\
                       +++ b/crlf_noeol.txt\n\
                       @@ -1,99 +1,99 @@\n\
                       \x20a\r\n\
                       -b\n\
                       \\ No newline at end of file\n\
                       +B\n\
                       \\ No newline at end of file\n";
    let out2 = run_libra_command_with_stdin(&["apply", "--recount"], p, noeol_patch);
    assert_cli_success(&out2, "apply --recount CRLF no-eol");
    assert_eq!(
        fs::read(p.join("crlf_noeol.txt")).expect("read crlf_noeol.txt"),
        b"a\r\nB",
        "apply --recount must preserve CRLF + missing final newline"
    );
}

#[test]
fn apply_recount_accepts_format_patch_signatures_and_dash_space_deletions() {
    let repo = init_repo();
    let p = repo.path();

    // (a) format-patch email with LF `-- \n2.47.0\n\n` (both right and wrong counts).
    for (label, header) in [
        ("right-counts", "@@ -1,3 +1,3 @@"),
        ("wrong-counts", "@@ -1,99 +1,99 @@"),
    ] {
        fs::write(p.join("f.txt"), b"a\nb\nc\n").expect("write f.txt");
        let fp = format!(
            "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
             From: Test <test@example.com>\n\
             Date: Mon, 1 Jan 2024 00:00:00 +0000\n\
             Subject: [PATCH] update f\n\
             \n\
             ---\n\
              f.txt | 2 +-\n\
              1 file changed, 1 insertion(+), 1 deletion(-)\n\
             \n\
             diff --git a/f.txt b/f.txt\n\
             --- a/f.txt\n\
             +++ b/f.txt\n\
             {header}\n\
             \x20a\n\
             -b\n\
             +B\n\
             \x20c\n\
             -- \n\
             2.47.0\n\
             \n"
        );
        let out = run_libra_command_with_stdin(&["apply", "--recount"], p, &fp);
        assert_cli_success(&out, &format!("apply --recount format-patch LF {label}"));
        assert_eq!(fs::read(p.join("f.txt")).expect("read f.txt"), b"a\nB\nc\n");
    }

    // (b) CRLF format-patch email with `-- \r\nlibra 0.30.805\r\n\r\n` and wrong counts.
    fs::write(p.join("fc.txt"), b"a\r\nb\r\nc\r\n").expect("write fc.txt");
    let fp_crlf = "diff --git a/fc.txt b/fc.txt\r\n\
                   --- a/fc.txt\r\n\
                   +++ b/fc.txt\r\n\
                   @@ -1,99 +1,99 @@\r\n\
                   \x20a\r\n\
                   -b\r\n\
                   +B\r\n\
                   \x20c\r\n\
                   -- \r\n\
                   libra 0.30.805\r\n\
                   \r\n";
    let out_crlf = run_libra_command_with_stdin(&["apply", "--recount"], p, fp_crlf);
    assert_cli_success(&out_crlf, "apply --recount format-patch CRLF");
    assert_eq!(
        fs::read(p.join("fc.txt")).expect("read fc.txt"),
        b"a\r\nB\r\nc\r\n"
    );

    // (c) Genuine deletion of `- ` mid-hunk, at EOF, and directly before a signature.
    fs::write(p.join("d1.txt"), b"a\n- \nc\n").expect("write d1.txt");
    let dash_mid = "diff --git a/d1.txt b/d1.txt\n--- a/d1.txt\n+++ b/d1.txt\n@@ -1,99 +1,99 @@\n a\n-- \n c\n";
    let out_d1 = run_libra_command_with_stdin(&["apply", "--recount"], p, dash_mid);
    assert_cli_success(&out_d1, "delete '- ' mid-hunk");
    assert_eq!(fs::read(p.join("d1.txt")).expect("read d1.txt"), b"a\nc\n");

    fs::write(p.join("d2.txt"), b"a\n- \n").expect("write d2.txt");
    let dash_eof =
        "diff --git a/d2.txt b/d2.txt\n--- a/d2.txt\n+++ b/d2.txt\n@@ -1,99 +1,99 @@\n a\n-- \n";
    let out_d2 = run_libra_command_with_stdin(&["apply", "--recount"], p, dash_eof);
    assert_cli_success(&out_d2, "delete '- ' at EOF");
    assert_eq!(fs::read(p.join("d2.txt")).expect("read d2.txt"), b"a\n");

    fs::write(p.join("d3.txt"), b"a\n- \n").expect("write d3.txt");
    let dash_before_sig = "diff --git a/d3.txt b/d3.txt\n--- a/d3.txt\n+++ b/d3.txt\n@@ -1,99 +1,99 @@\n a\n-- \n-- \n2.47.0\n";
    let out_d3 = run_libra_command_with_stdin(&["apply", "--recount"], p, dash_before_sig);
    assert_cli_success(&out_d3, "delete '- ' before signature");
    assert_eq!(fs::read(p.join("d3.txt")).expect("read d3.txt"), b"a\n");

    // (d) Malformed junk lines inside a hunk body are still rejected.
    fs::write(p.join("bad.txt"), b"a\nb\nc\n").expect("write bad.txt");
    let junk_before_next_hunk = "diff --git a/bad.txt b/bad.txt\n--- a/bad.txt\n+++ b/bad.txt\n@@ -1,3 +1,3 @@\n a\n-- \nGARBAGE\n@@ -2,1 +2,1 @@\n-b\n+B\n";
    let out_bad = run_libra_command_with_stdin(&["apply", "--recount"], p, junk_before_next_hunk);
    assert!(
        !out_bad.status.success(),
        "junk between hunks must still fail under --recount"
    );
    assert_eq!(
        fs::read(p.join("bad.txt")).expect("read bad.txt"),
        b"a\nb\nc\n"
    );
}

// =========================================================================
// Codex R2 Regression Tests: --cached mode preservation, FIFO non-blocking,
// --index filemode mismatch, and file-to-directory replacement
// =========================================================================

#[cfg(unix)]
#[test]
fn apply_cached_preserves_existing_executable_and_symlink_modes() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = init_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], p),
        "config name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e.com"], p),
        "config email",
    );

    fs::write(p.join("run.sh"), "#!/bin/sh\necho old\n").expect("write run.sh");
    fs::set_permissions(p.join("run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod run.sh");
    symlink("old-target", p.join("mylink")).expect("create mylink");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh", "mylink"], p),
        "add exec and symlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // 1. Patch executable file via --cached without a mode header: must stay 100755.
    let exec_patch =
        "--- a/run.sh\n+++ b/run.sh\n@@ -1,2 +1,2 @@\n #!/bin/sh\n-echo old\n+echo new\n";
    let out_exec = run_libra_command_with_stdin(&["apply", "--cached"], p, exec_patch);
    assert_cli_success(&out_exec, "apply --cached on 100755");
    assert_eq!(
        fs::read_to_string(p.join("run.sh")).expect("read worktree run.sh"),
        "#!/bin/sh\necho old\n",
        "--cached must leave worktree run.sh untouched"
    );

    // 2. Patch symlink via --cached without a mode header: must stay 120000.
    let sym_patch = "diff --git a/mylink b/mylink\n\
                     --- a/mylink\n\
                     +++ b/mylink\n\
                     @@ -1 +1 @@\n\
                     -old-target\n\
                     \\ No newline at end of file\n\
                     +new-target\n\
                     \\ No newline at end of file\n";
    let out_sym = run_libra_command_with_stdin(&["apply", "--cached"], p, sym_patch);
    assert_cli_success(&out_sym, "apply --cached on 120000");
    assert_eq!(
        fs::read_link(p.join("mylink")).expect("readlink mylink"),
        std::path::Path::new("old-target"),
        "--cached must leave worktree symlink untouched"
    );

    // 3. Brand-new file via --cached without mode header still gets 100644.
    let new_patch = "--- /dev/null\n+++ b/fresh.txt\n@@ -0,0 +1 @@\n+hello\n";
    let out_new = run_libra_command_with_stdin(&["apply", "--cached"], p, new_patch);
    assert_cli_success(&out_new, "apply --cached new file");

    let stage = run_libra_command(&["ls-files", "--stage"], p);
    assert_cli_success(&stage, "ls-files --stage");
    let stage_out = String::from_utf8_lossy(&stage.stdout);
    assert!(
        stage_out
            .lines()
            .any(|line| line.starts_with("100755 ") && line.ends_with("\trun.sh")),
        "run.sh must retain mode 100755 in index:\n{stage_out}"
    );
    assert!(
        stage_out
            .lines()
            .any(|line| line.starts_with("120000 ") && line.ends_with("\tmylink")),
        "mylink must retain mode 120000 in index:\n{stage_out}"
    );
    assert!(
        stage_out
            .lines()
            .any(|line| line.starts_with("100644 ") && line.ends_with("\tfresh.txt")),
        "fresh.txt must receive mode 100644 in index:\n{stage_out}"
    );

    // Verify the cached symlink blob actually updated to `new-target`.
    let sym_oid = stage_out
        .lines()
        .find(|line| line.ends_with("\tmylink"))
        .and_then(|line| line.split_whitespace().nth(1))
        .expect("mylink oid");
    let cat = run_libra_command(&["cat-file", "-p", sym_oid], p);
    assert_cli_success(&cat, "cat-file mylink");
    assert_eq!(cat.stdout, b"new-target");
}

#[cfg(unix)]
#[test]
fn apply_rejects_fifo_target_without_hanging() {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let repo = init_repo();
    let p = repo.path();
    let fifo = p.join("pipe.txt");
    let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("cstr");
    // SAFETY: `c_fifo` is a valid NUL-terminated path inside our tempdir.
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

    let patch = "--- a/pipe.txt\n+++ b/pipe.txt\n@@ -1 +1 @@\n-old\n+new\n";
    for args in [&["apply"][..], &["apply", "--index"][..]] {
        let out = run_libra_command_with_stdin(args, p, patch);
        assert!(
            !out.status.success(),
            "{args:?} targeting a FIFO must fail immediately without hanging"
        );
    }
}

#[cfg(unix)]
#[test]
fn apply_index_rejects_worktree_mode_mismatch() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], p),
        "config name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e.com"], p),
        "config email",
    );
    fs::write(p.join("f.txt"), "a\nb\nc\n").expect("write f.txt");
    fs::set_permissions(p.join("f.txt"), fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // Unstaged chmod +x makes worktree mode diverge from 100644 index entry.
    fs::set_permissions(p.join("f.txt"), fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    let out = run_libra_command_with_stdin(&["apply", "--index"], p, MODIFY_PATCH);
    assert!(
        !out.status.success(),
        "apply --index must reject worktree/index mode mismatch when core.filemode=true"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not match index"),
        "expected 'does not match index', got: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "a\nb\nc\n",
        "worktree must remain untouched on mode mismatch"
    );

    // With core.filemode=false, the executable bit difference is ignored.
    assert_cli_success(
        &run_libra_command(&["config", "core.filemode", "false"], p),
        "set core.filemode false",
    );
    let out_ok = run_libra_command_with_stdin(&["apply", "--index"], p, MODIFY_PATCH);
    assert_cli_success(&out_ok, "apply --index with core.filemode=false");
    assert_eq!(
        fs::read_to_string(p.join("f.txt")).expect("read f.txt"),
        "a\nB\nc\n"
    );
}

#[test]
fn apply_file_to_directory_replacement_succeeds_and_rejects_symlink_ancestor() {
    let forward_patch = concat!(
        "diff --git a/a b/a\n",
        "deleted file mode 100644\n",
        "--- a/a\n",
        "+++ /dev/null\n",
        "@@ -1 +0,0 @@\n",
        "-hello\n",
        "diff --git a/a/b b/a/b\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/a/b\n",
        "@@ -0,0 +1 @@\n",
        "+child\n",
    );
    let reverse_order_patch = concat!(
        "diff --git a/a/b b/a/b\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/a/b\n",
        "@@ -0,0 +1 @@\n",
        "+child\n",
        "diff --git a/a b/a\n",
        "deleted file mode 100644\n",
        "--- a/a\n",
        "+++ /dev/null\n",
        "@@ -1 +0,0 @@\n",
        "-hello\n",
    );

    let init_with_file_a = || {
        let repo = init_repo();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "T"], p),
            "config name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "t@e.com"], p),
            "config email",
        );
        fs::write(p.join("a"), "hello\n").expect("write a");
        assert_cli_success(&run_libra_command(&["add", "a"], p), "add a");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
            "commit a",
        );
        repo
    };

    // (a) Default worktree apply: delete a, add a/b
    let repo1 = init_with_file_a();
    let out1 = run_libra_command_with_stdin(&["apply"], repo1.path(), forward_patch);
    assert_cli_success(&out1, "default apply file-to-dir");
    assert_eq!(
        fs::read_to_string(repo1.path().join("a/b")).expect("read a/b"),
        "child\n"
    );

    // (b) Reverse section order: add a/b, delete a
    let repo2 = init_with_file_a();
    let out2 = run_libra_command_with_stdin(&["apply"], repo2.path(), reverse_order_patch);
    assert_cli_success(&out2, "reverse-order apply file-to-dir");
    assert_eq!(
        fs::read_to_string(repo2.path().join("a/b")).expect("read a/b"),
        "child\n"
    );

    // (c) --index and --cached file-to-dir replacement
    let repo3 = init_with_file_a();
    let out3 = run_libra_command_with_stdin(&["apply", "--index"], repo3.path(), forward_patch);
    assert_cli_success(&out3, "apply --index file-to-dir");
    assert_eq!(
        fs::read_to_string(repo3.path().join("a/b")).expect("read a/b"),
        "child\n"
    );
    let stage3 = run_libra_command(&["ls-files", "--stage"], repo3.path());
    assert_cli_success(&stage3, "ls-files --stage after --index");
    let stage3_out = String::from_utf8_lossy(&stage3.stdout);
    assert!(
        stage3_out.lines().any(|line| line.ends_with("\ta/b")),
        "expected a/b staged:\n{stage3_out}"
    );
    assert!(
        !stage3_out.lines().any(|line| line.ends_with("\ta")),
        "old file a must be removed from index:\n{stage3_out}"
    );

    let repo4 = init_with_file_a();
    let out4 = run_libra_command_with_stdin(&["apply", "--cached"], repo4.path(), forward_patch);
    assert_cli_success(&out4, "apply --cached file-to-dir");
    assert!(
        repo4.path().join("a").is_file(),
        "--cached must leave worktree file a untouched"
    );
    let stage4 = run_libra_command(&["ls-files", "--stage"], repo4.path());
    assert_cli_success(&stage4, "ls-files --stage after --cached");
    let stage4_out = String::from_utf8_lossy(&stage4.stdout);
    assert!(stage4_out.lines().any(|line| line.ends_with("\ta/b")));
    assert!(!stage4_out.lines().any(|line| line.ends_with("\ta")));

    // (d) Existing symlink parent above `a` must still be rejected fail-closed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let repo5 = init_repo();
        let outside = tempdir().expect("outside");
        fs::write(outside.path().join("a"), "hello\n").expect("write outside a");
        symlink(outside.path(), repo5.path().join("link")).expect("create link");
        let symlink_patch = concat!(
            "diff --git a/link/a b/link/a\n",
            "deleted file mode 100644\n",
            "--- a/link/a\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-hello\n",
            "diff --git a/link/a/b b/link/a/b\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/link/a/b\n",
            "@@ -0,0 +1 @@\n",
            "+child\n",
        );
        let out5 = run_libra_command_with_stdin(&["apply"], repo5.path(), symlink_patch);
        assert_eq!(
            out5.status.code(),
            Some(128),
            "symlink parent above deleted file must exit 128, stderr: {}",
            String::from_utf8_lossy(&out5.stderr)
        );
        assert_eq!(
            fs::read_to_string(outside.path().join("a")).expect("outside a intact"),
            "hello\n"
        );
        assert!(!outside.path().join("a/b").exists());
    }
}

#[test]
fn apply_three_way_resolves_abbreviated_packed_base_after_repack() {
    let repo = init_repo();
    let p = repo.path();

    let base_content = "line1\nline2\nline3\nline4\nline5\nline6\n";
    fs::write(p.join("story.txt"), base_content).expect("write story.txt");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "config user.email",
    );
    assert_cli_success(&run_libra_command(&["add", "story.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial story"], p),
        "commit",
    );

    // Record the committed base blob OID from `ls-files --stage`.
    let stage_out = run_libra_command(&["ls-files", "--stage", "story.txt"], p);
    assert_cli_success(&stage_out, "ls-files --stage");
    let stage_text = String::from_utf8_lossy(&stage_out.stdout);
    let base_oid = stage_text
        .split_whitespace()
        .nth(1)
        .expect("stage output must contain blob OID")
        .to_string();
    assert!(
        base_oid.len() >= 40,
        "expected full blob OID, got: {base_oid}"
    );
    let base_short = &base_oid[..7];

    // Repack all objects into a packfile and prune loose objects.
    let repack_out = run_libra_command(&["repack", "-a", "-d"], p);
    assert_cli_success(&repack_out, "repack -a -d");

    // Verify the base blob is NO LONGER loose and lives only inside a packfile.
    let loose_path = p
        .join(".libra")
        .join("objects")
        .join(&base_oid[..2])
        .join(&base_oid[2..]);
    assert!(
        !loose_path.exists(),
        "repack -a -d must remove loose base blob at {}",
        loose_path.display()
    );
    let pack_dir = p.join(".libra").join("objects").join("pack");
    let has_pack_and_idx = fs::read_dir(&pack_dir)
        .expect("read pack dir")
        .flatten()
        .any(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|ext| ext == "idx")
                && path.with_extension("pack").is_file()
        });
    assert!(
        has_pack_and_idx,
        "expected packed .pack + .idx under {}",
        pack_dir.display()
    );

    // Diverge line 1 in the working tree so direct apply fails on context mismatch,
    // forcing `--3way` to look up the abbreviated base blob in the packfile.
    fs::write(
        p.join("story.txt"),
        "LINE1_OURS\nline2\nline3\nline4\nline5\nline6\n",
    )
    .expect("diverge worktree");

    let patch = format!(
        "diff --git a/story.txt b/story.txt\n\
         index {base_short}..1111111 100644\n\
         --- a/story.txt\n\
         +++ b/story.txt\n\
         @@ -1,6 +1,6 @@\n\
         \x20line1\n\
         \x20line2\n\
         -line3\n\
         +LINE3_THEIRS\n\
         \x20line4\n\
         \x20line5\n\
         \x20line6\n"
    );

    // Without `--3way`, the diverged context must fail to apply.
    let plain = run_libra_command_with_stdin(&["apply"], p, &patch);
    assert!(
        !plain.status.success(),
        "plain apply should fail on diverged context"
    );

    // With `--3way`, abbreviated packed base OID resolves cleanly and merges!
    let three_way = run_libra_command_with_stdin(&["apply", "--3way"], p, &patch);
    assert_cli_success(&three_way, "apply --3way against packed abbreviated base");

    let expected = "LINE1_OURS\nline2\nLINE3_THEIRS\nline4\nline5\nline6\n";
    assert_eq!(
        fs::read_to_string(p.join("story.txt")).expect("read merged story.txt"),
        expected
    );
}

#[test]
fn apply_index_before_replace_failure_rolls_back_worktree_and_preserves_index() {
    let repo = init_repo();
    let p = repo.path();

    fs::write(p.join("keep.txt"), "orig\n").expect("write keep.txt");
    fs::write(p.join("del.txt"), "gone\n").expect("write del.txt");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command(&["add", "keep.txt", "del.txt"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], p),
        "commit",
    );

    let index_path = p.join(".libra/index");
    let index_before = fs::read(&index_path).expect("read index before apply");

    let patch = concat!(
        "diff --git a/del.txt b/del.txt\n",
        "deleted file mode 100644\n",
        "--- a/del.txt\n",
        "+++ /dev/null\n",
        "@@ -1 +0,0 @@\n",
        "-gone\n",
        "diff --git a/keep.txt b/keep.txt\n",
        "--- a/keep.txt\n",
        "+++ b/keep.txt\n",
        "@@ -1 +1 @@\n",
        "-orig\n",
        "+patched\n",
        "diff --git a/newdir/added.txt b/newdir/added.txt\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/newdir/added.txt\n",
        "@@ -0,0 +1 @@\n",
        "+added\n",
    );
    let patch_file = p.join("multi.patch");
    fs::write(&patch_file, patch).expect("write multi.patch");

    let failed = run_libra_command_with_env(
        &["apply", "--index", patch_file.to_str().expect("utf8")],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_INDEX_TX_FAIL", "before-replace"),
        ],
    );
    assert!(
        !failed.status.success(),
        "apply --index with before-replace failpoint must fail"
    );

    // Pre-replace failure must preserve the on-disk index verbatim AND roll
    // back every worktree mutation (deleted, modified, and created paths).
    assert_eq!(
        fs::read(&index_path).expect("read index after failure"),
        index_before,
        "pre-replace failure must leave index bytes untouched"
    );
    assert_eq!(
        fs::read_to_string(p.join("keep.txt")).expect("keep.txt restored"),
        "orig\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("del.txt")).expect("del.txt restored"),
        "gone\n"
    );
    assert!(
        !p.join("newdir/added.txt").exists() && !p.join("newdir").exists(),
        "newly created file and parent directory must be removed on rollback"
    );
}

#[test]
fn apply_index_epoch_file_failure_keeps_worktree_synced_with_committed_index() {
    let repo = init_repo();
    let p = repo.path();

    fs::write(p.join("keep.txt"), "orig\n").expect("write keep.txt");
    fs::write(p.join("del.txt"), "gone\n").expect("write del.txt");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command(&["add", "keep.txt", "del.txt"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], p),
        "commit",
    );

    let index_path = p.join(".libra/index");
    let patch = concat!(
        "diff --git a/del.txt b/del.txt\n",
        "deleted file mode 100644\n",
        "--- a/del.txt\n",
        "+++ /dev/null\n",
        "@@ -1 +0,0 @@\n",
        "-gone\n",
        "diff --git a/keep.txt b/keep.txt\n",
        "--- a/keep.txt\n",
        "+++ b/keep.txt\n",
        "@@ -1 +1 @@\n",
        "-orig\n",
        "+patched\n",
        "diff --git a/newdir/added.txt b/newdir/added.txt\n",
        "new file mode 100644\n",
        "--- /dev/null\n",
        "+++ b/newdir/added.txt\n",
        "@@ -0,0 +1 @@\n",
        "+added\n",
    );
    let patch_file = p.join("multi.patch");
    fs::write(&patch_file, patch).expect("write multi.patch");

    let failed = run_libra_command_with_env(
        &["apply", "--index", patch_file.to_str().expect("utf8")],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_INDEX_TX_FAIL", "epoch-file"),
        ],
    );
    assert!(
        !failed.status.success(),
        "apply --index with epoch-file failpoint must fail"
    );
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("epoch sidecar"),
        "expected epoch-sidecar hint in stderr, got: {stderr}"
    );

    // Post-replace epoch-sidecar failure means `.libra/index` was already
    // atomically replaced; worktree MUST remain synchronized with it instead
    // of rolling back to pre-patch contents.
    let updated_index =
        git_internal::internal::index::Index::load(&index_path).expect("load replaced index");
    assert!(
        !updated_index.tracked("del.txt", 0),
        "committed index must reflect del.txt removal"
    );
    assert!(
        updated_index.tracked("newdir/added.txt", 0),
        "committed index must track newdir/added.txt"
    );
    assert!(
        !p.join("del.txt").exists(),
        "worktree del.txt must stay removed to match committed index"
    );
    assert_eq!(
        fs::read_to_string(p.join("keep.txt")).expect("keep.txt stays patched"),
        "patched\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("newdir/added.txt")).expect("newdir/added.txt stays added"),
        "added\n"
    );
}

// ===========================================================================
// SAA-09 (#831): corrupt patch <file>:<line>, binary/rename --stat --summary
// ===========================================================================

/// SAA-09 AC1 (`t/t4012-diff-binary.sh#7` / TC-1183): `apply --stat --summary broken`
/// detects a corrupted hunk line (`xCIT`), exits 128, writes nothing, and prints
/// `error: corrupt patch at broken:<line>` where `<line>` is the exact 1-based
/// line of `xCIT` in `broken` (plus `<stdin>:<line>`, preamble offset, and JSON mode).
#[test]
fn saa09_t4012_7_corrupt_patch_reports_exact_file_and_line() {
    let repo = init_repo();
    let p = repo.path();
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "CIT\nline2\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    fs::write(p.join("a.txt"), "NEW\nline2\n").expect("edit a.txt");
    let diff = run_libra_command(&["diff"], p);
    assert_cli_success(&diff, "diff");
    assert_cli_success(&run_libra_command(&["reset", "--hard", "HEAD"], p), "reset");

    let broken_text = String::from_utf8_lossy(&diff.stdout).replace("-CIT", "xCIT");
    let expected_line = broken_text
        .lines()
        .enumerate()
        .find_map(|(idx, line)| (line == "xCIT").then_some(idx + 1))
        .expect("xCIT line present in broken");
    fs::write(p.join("broken"), &broken_text).expect("write broken");

    // 1. Named file `broken`: human stderr matches `error.*broken:<line>$`.
    let out = run_libra_command(&["apply", "--stat", "--summary", "broken"], p);
    assert_eq!(out.status.code(), Some(128), "corrupt patch exits 128");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let trimmed = stderr.trim_end();
    assert_eq!(
        trimmed,
        format!("error: corrupt patch at broken:{expected_line}"),
        "exact Git diagnostic for t4012#7"
    );
    assert_eq!(
        fs::read_to_string(p.join("a.txt")).expect("read a.txt"),
        "CIT\nline2\n",
        "worktree untouched"
    );

    // 2. Stdin: reports `<stdin>:<line>`.
    let stdin_out =
        run_libra_command_with_stdin(&["apply", "--stat", "--summary"], p, &broken_text);
    assert_eq!(stdin_out.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(&stdin_out.stderr).trim_end(),
        format!("error: corrupt patch at <stdin>:{expected_line}")
    );

    // 3. Patch with a 3-line preamble before `diff --git` preserves exact 1-based line offset.
    let preamble_text = format!("Subject: patch\n\npreamble line\n{broken_text}");
    fs::write(p.join("with_preamble.patch"), &preamble_text).expect("write preamble patch");
    let pre_out = run_libra_command(&["apply", "--stat", "--summary", "with_preamble.patch"], p);
    assert_eq!(pre_out.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(&pre_out.stderr).trim_end(),
        format!(
            "error: corrupt patch at with_preamble.patch:{}",
            expected_line + 3
        )
    );

    // 4. `--json` and `LIBRA_ERROR_JSON=1` emit structured JSON with exact file:line & LBR-CLI-002.
    let json_out = run_libra_command(&["--json", "apply", "--stat", "--summary", "broken"], p);
    assert_eq!(json_out.status.code(), Some(128));
    let (_h, report) = parse_cli_error_stderr(&json_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(
        report.message,
        format!("corrupt patch at broken:{expected_line}")
    );
}

/// SAA-09 AC2: corrupt binary patch payloads or unrecognized binary markers
/// fail closed with `<file>:<line>` even in report-only modes (`--stat`,
/// `--numstat`, `--summary`) rather than being silently skipped.
#[test]
fn saa09_corrupt_binary_patch_reports_file_and_line_in_report_modes() {
    let repo = init_repo();
    let p = repo.path();

    // 1. Corrupt base85 line on line 6.
    let bad_base85 = "\
diff --git a/bin.dat b/bin.dat\n\
new file mode 100644\n\
index 0000000..1111111\n\
GIT binary patch\n\
literal 9\n\
!!!!BAD!!!!\n\
\n";
    fs::write(p.join("bin_corrupt.patch"), bad_base85).expect("write bin_corrupt");
    for mode in ["--stat", "--numstat", "--summary", "--check"] {
        let out = run_libra_command(&["apply", mode, "bin_corrupt.patch"], p);
        assert_eq!(out.status.code(), Some(128), "{mode} must exit 128");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).trim_end(),
            "error: corrupt binary patch at bin_corrupt.patch:6: !!!!BAD!!!!",
            "{mode} exact corrupt binary diagnostic"
        );
    }

    // 2. Unrecognized binary patch kind (`bogus 9` after `GIT binary patch` on line 4).
    let unrec = "\
diff --git a/bin.dat b/bin.dat\n\
new file mode 100644\n\
index 0000000..1111111\n\
GIT binary patch\n\
bogus 9\n\
\n";
    fs::write(p.join("bin_unrec.patch"), unrec).expect("write bin_unrec");
    let out = run_libra_command(&["apply", "--stat", "--summary", "bin_unrec.patch"], p);
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim_end(),
        "error: unrecognized binary patch at bin_unrec.patch:4"
    );

    // 3. Declared length mismatch (`literal 99` vs 5-byte payload).
    let wrong_size_hunk = ap07_binary_hunk("literal", b"short").replace("literal 5", "literal 99");
    let wrong_size = format!("diff --git a/bin.dat b/bin.dat\n{wrong_size_hunk}");
    fs::write(p.join("bin_size.patch"), &wrong_size).expect("write bin_size");
    let out = run_libra_command(&["apply", "--stat", "--summary", "bin_size.patch"], p);
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("error: corrupt binary patch at bin_size.patch:"),
        "wrong size must report file:line: {stderr}"
    );
}

/// SAA-09 AC3 (`t/t4012-diff-binary.sh#10` / TC-1182): `diff --cached --binary`
/// fed to `apply --stat --summary`, plus rename and copy summary formatting
/// matching Git (`rename dir/sub/{old.txt => new.txt} (100%)`, `copy ...`).
#[test]
fn saa09_t4012_10_diff_cached_binary_and_rename_copy_summary() {
    let repo = init_repo();
    let p = repo.path();
    configure_identity_via_cli(p);

    // Commit initial binary + text files.
    fs::write(p.join("bin.dat"), b"\x00\x01\x02init\x00").expect("write bin.dat");
    fs::write(p.join("text.txt"), "hello\nworld\n").expect("write text.txt");
    assert_cli_success(
        &run_libra_command(&["add", "bin.dat", "text.txt"], p),
        "add init",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );

    // Stage binary update, new binary file, and text edit.
    fs::write(p.join("bin.dat"), b"\x00\x01\x02updated\x00").expect("update bin.dat");
    fs::write(p.join("newbin.dat"), b"\x00\xffnew\x00").expect("new bin");
    fs::write(p.join("text.txt"), "hello\nlibra\n").expect("update text");
    assert_cli_success(
        &run_libra_command(&["add", "bin.dat", "newbin.dat", "text.txt"], p),
        "stage changes",
    );

    // `libra diff --cached --binary > current && libra apply --stat --summary current`
    let diff = run_libra_command(&["diff", "--cached", "--binary"], p);
    assert_cli_success(&diff, "diff --cached --binary");
    fs::write(p.join("current"), &diff.stdout).expect("write current");

    let out = run_libra_command(&["apply", "--stat", "--summary", "current"], p);
    assert_cli_success(&out, "apply --stat --summary current");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("bin.dat") && stdout.contains("Bin"),
        "{stdout}"
    );
    assert!(
        stdout.contains("newbin.dat") && stdout.contains("create mode 100644 newbin.dat"),
        "{stdout}"
    );
    assert!(stdout.contains("text.txt"), "{stdout}");

    // Verify rename (shared prefix + disjoint prefix + mode change) and copy summaries.
    let rc_patch = concat!(
        "diff --git a/dir/sub/old.txt b/dir/sub/new.txt\n",
        "similarity index 100%\n",
        "rename from dir/sub/old.txt\n",
        "rename to dir/sub/new.txt\n",
        "diff --git a/a/b/orig.txt b/c/d/moved.txt\n",
        "similarity index 70%\n",
        "rename from a/b/orig.txt\n",
        "rename to c/d/moved.txt\n",
        "old mode 100644\n",
        "new mode 100755\n",
        "--- a/a/b/orig.txt\n",
        "+++ b/c/d/moved.txt\n",
        "@@ -1,2 +1,2 @@\n",
        " line1\n",
        "-old\n",
        "+new\n",
        "diff --git a/a/b/orig.txt b/a/b/copy.txt\n",
        "similarity index 100%\n",
        "copy from a/b/orig.txt\n",
        "copy to a/b/copy.txt\n",
        "diff --git a/gone.txt b/gone.txt\n",
        "deleted file mode 100644\n",
        "index e69de29..0000000\n",
    );
    fs::write(p.join("rc.patch"), rc_patch).expect("write rc.patch");
    let rc_out = run_libra_command(&["apply", "--stat", "--summary", "rc.patch"], p);
    assert_cli_success(&rc_out, "apply --stat --summary rc.patch");
    let rc_stdout = String::from_utf8_lossy(&rc_out.stdout);
    assert!(
        rc_stdout.contains(" rename dir/sub/{old.txt => new.txt} (100%)\n"),
        "shared-prefix rename: {rc_stdout}"
    );
    assert!(
        rc_stdout.contains(" rename a/b/orig.txt => c/d/moved.txt (70%)\n"),
        "disjoint-prefix rename: {rc_stdout}"
    );
    assert!(
        rc_stdout.contains(" mode change 100644 => 100755 c/d/moved.txt\n"),
        "rename with mode change: {rc_stdout}"
    );
    assert!(
        rc_stdout.contains(" copy a/b/{orig.txt => copy.txt} (100%)\n"),
        "shared-prefix copy: {rc_stdout}"
    );
    assert!(
        rc_stdout.contains(" delete mode 100644 gone.txt\n"),
        "delete mode: {rc_stdout}"
    );
}

/// DFP-22 (#856 / t4065#5): `libra apply` applies non-rename cross-path
/// `--no-index` patches (`diff --git a/pre b/post`, `--- a/pre`, `+++ b/post`)
/// by reading `pre` and writing `post` even when `post` does not exist on disk,
/// preserving `-R` reverse and path-traversal safety checks on both paths.
#[test]
fn dfp22_apply_cross_path_no_index_anchored_t4065() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");

    let pre = "a\nb\nc\nd\n";
    let post = "a\nX\nc\nY\n";
    fs::write(p.join("pre"), pre).expect("write pre");
    fs::write(p.join("post"), post).expect("write post");

    let diff_out = run_libra_command(
        &[
            "diff",
            "--no-index",
            "--anchored=a",
            "--anchored=c",
            "pre",
            "post",
        ],
        p,
    );
    assert_eq!(
        diff_out.status.code(),
        Some(1),
        "diff --no-index must exit 1 on differing files; stderr={}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let patch_path = p.join("diff.patch");
    fs::write(&patch_path, &diff_out.stdout).expect("write diff.patch");

    // Move `post` away as in `t4065-diff-anchored.sh#5`.
    fs::rename(p.join("post"), p.join("expected_post")).expect("mv post expected_post");
    assert!(!p.join("post").exists());

    // `--stat`, `--numstat`, `--summary`, and `--check` all succeed while `post` is absent.
    let stat_out = run_libra_command(&["apply", "--stat", "diff.patch"], p);
    assert_cli_success(&stat_out, "apply --stat cross-path");
    assert!(
        String::from_utf8_lossy(&stat_out.stdout).contains("post"),
        "stat should reference post: {}",
        String::from_utf8_lossy(&stat_out.stdout)
    );
    let numstat_out = run_libra_command(&["apply", "--numstat", "diff.patch"], p);
    assert_cli_success(&numstat_out, "apply --numstat cross-path");
    let summary_out = run_libra_command(&["apply", "--summary", "diff.patch"], p);
    assert_cli_success(&summary_out, "apply --summary cross-path");
    let check_out = run_libra_command(&["apply", "--check", "diff.patch"], p);
    assert_cli_success(&check_out, "apply --check cross-path");
    assert!(!p.join("post").exists(), "--check must not write post");

    // Apply patch: creates `post` matching `expected_post`, leaving `pre` intact.
    let apply_out = run_libra_command(&["apply", "diff.patch"], p);
    assert_cli_success(&apply_out, "apply cross-path diff.patch");
    assert_eq!(
        fs::read_to_string(p.join("post")).expect("read post"),
        fs::read_to_string(p.join("expected_post")).expect("read expected_post"),
        "post must be byte-identical to expected_post"
    );
    assert_eq!(
        fs::read_to_string(p.join("pre")).expect("read pre"),
        pre,
        "pre must remain intact"
    );

    // Reverse `-R`: remove `pre`, apply `-R diff.patch` to reconstruct `pre` from `post`.
    fs::remove_file(p.join("pre")).expect("rm pre");
    let rev_out = run_libra_command(&["apply", "-R", "diff.patch"], p);
    assert_cli_success(&rev_out, "apply -R cross-path diff.patch");
    assert_eq!(
        fs::read_to_string(p.join("pre")).expect("read restored pre"),
        pre,
        "reverse apply must reconstruct pre from post"
    );

    // Path-traversal safety guard rejects `../escape` on either old or new side.
    let bad_old = "\
diff --git a/../escape b/post
--- a/../escape
+++ b/post
@@ -1 +1 @@
-a
+b
";
    fs::write(p.join("bad_old.patch"), bad_old).expect("write bad_old.patch");
    let bad_old_out = run_libra_command(&["apply", "bad_old.patch"], p);
    assert!(
        !bad_old_out.status.success(),
        "path traversal on old side must fail"
    );
    let bad_new = "\
diff --git a/pre b/../escape
--- a/pre
+++ b/../escape
@@ -1 +1 @@
-a
+b
";
    fs::write(p.join("bad_new.patch"), bad_new).expect("write bad_new.patch");
    let bad_new_out = run_libra_command(&["apply", "bad_new.patch"], p);
    assert!(
        !bad_new_out.status.success(),
        "path traversal on new side must fail"
    );
}

/// DFP-02 (#544 / t4124-apply-ws-rule.sh): `libra apply` supports
/// `--whitespace=<nowarn|warn|fix|strip|error|error-all>` honoring
/// `core.whitespace` and `.gitattributes`, rejects whitespace errors with exit
/// 128 under `error`/`error-all`, and does NOT falsely flag incomplete context
/// or corrected EOF lines (`t4124` #81..#85).
#[test]
fn dfp02_apply_whitespace_modes_and_t4124_rules() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "WS Tester"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "ws@example.com"], p),
        "user.email",
    );

    // Invalid `--whitespace` action fails with exit 129.
    fs::write(p.join("target"), "a\nb\n").expect("write target");
    assert_cli_success(&run_libra_command(&["add", "target"], p), "add target");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], p),
        "commit init",
    );
    fs::write(p.join("target"), "a\nb   \n").expect("write trailing ws");
    let p_ws = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_ws, "diff-files -p target");
    fs::write(p.join("ws.patch"), &p_ws.stdout).expect("write ws.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "checkout target",
    );

    let bogus = run_libra_command(&["apply", "--whitespace=bogus", "ws.patch"], p);
    assert_eq!(bogus.status.code(), Some(129));

    // `--whitespace=error` and `--whitespace=error --check`: exit 128, worktree untouched.
    for extra in [
        &["apply", "--whitespace=error", "ws.patch"][..],
        &["apply", "--whitespace=error", "--check", "ws.patch"][..],
    ] {
        let out = run_libra_command(extra, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "{extra:?} must exit 128; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("ws.patch:")
                && stderr.contains("trailing whitespace.")
                && stderr.contains("error: 1 line adds whitespace errors."),
            "{extra:?} stderr mismatch:\n{stderr}"
        );
        assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\nb\n");
    }

    // `--whitespace=nowarn`: silent exit 0, whitespace preserved.
    let nowarn = run_libra_command(&["apply", "--whitespace=nowarn", "ws.patch"], p);
    assert_cli_success(&nowarn, "apply --whitespace=nowarn");
    assert!(nowarn.stderr.is_empty());
    assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\nb   \n");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // `--whitespace=warn`: warns on stderr, exit 0, whitespace preserved.
    let warn = run_libra_command(&["apply", "--whitespace=warn", "ws.patch"], p);
    assert_cli_success(&warn, "apply --whitespace=warn");
    let warn_err = String::from_utf8_lossy(&warn.stderr);
    assert!(
        warn_err.contains("trailing whitespace.")
            && warn_err.contains("warning: 1 line adds whitespace errors."),
        "warn stderr:\n{warn_err}"
    );
    assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\nb   \n");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // `--whitespace=fix` and `--whitespace=strip`: strip trailing whitespace.
    for mode in ["fix", "strip"] {
        let out = run_libra_command(&["apply", &format!("--whitespace={mode}"), "ws.patch"], p);
        assert_cli_success(&out, &format!("apply --whitespace={mode}"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning: 1 line applied after fixing whitespace errors."),
            "{mode} stderr:\n{stderr}"
        );
        assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\nb\n");
        assert_cli_success(
            &run_libra_command(&["checkout", "--", "target"], p),
            "reset",
        );
    }

    // `error` squelches past 5 errors vs `error-all` emits all 7 errors.
    fs::write(p.join("target"), "a\n1 \n2 \n3 \n4 \n5 \n6 \n7 \n").expect("write 7 ws");
    let p7 = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p7, "diff-files 7");
    fs::write(p.join("ws7.patch"), &p7.stdout).expect("write ws7.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    let err5 = run_libra_command(&["apply", "--whitespace=error", "ws7.patch"], p);
    assert_eq!(err5.status.code(), Some(128));
    let err5_s = String::from_utf8_lossy(&err5.stderr);
    assert!(
        err5_s.contains("warning: squelched 2 whitespace errors")
            && err5_s.contains("error: 7 lines add whitespace errors."),
        "err5 stderr:\n{err5_s}"
    );
    let err_all = run_libra_command(&["apply", "--whitespace=error-all", "ws7.patch"], p);
    assert_eq!(err_all.status.code(), Some(128));
    let err_all_s = String::from_utf8_lossy(&err_all.stderr);
    assert!(
        !err_all_s.contains("squelched")
            && err_all_s.contains("error: 7 lines add whitespace errors.")
            && err_all_s.matches("trailing whitespace.").count() == 7,
        "err_all stderr:\n{err_all_s}"
    );

    // `core.whitespace` rules: `-blank-at-eol`, `tab-in-indent`, `indent-with-non-tab`, `cr-at-eol`, `blank-at-eof`.
    let neg_eol = run_libra_command(
        &[
            "-c",
            "core.whitespace=-blank-at-eol",
            "apply",
            "--whitespace=error",
            "--check",
            "ws.patch",
        ],
        p,
    );
    assert_cli_success(&neg_eol, "-c core.whitespace=-blank-at-eol");

    // `tab-in-indent`
    fs::write(p.join("target"), "a\n\tfoo\n").expect("write tab");
    let p_tab = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_tab, "diff-files tab");
    fs::write(p.join("tab.patch"), &p_tab.stdout).expect("write tab.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let tii = run_libra_command(
        &[
            "-c",
            "core.whitespace=tab-in-indent",
            "apply",
            "--whitespace=error",
            "tab.patch",
        ],
        p,
    );
    assert_eq!(tii.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&tii.stderr).contains("tab in indent."));
    let tii_fix = run_libra_command(
        &[
            "-c",
            "core.whitespace=tab-in-indent",
            "apply",
            "--whitespace=fix",
            "tab.patch",
        ],
        p,
    );
    assert_cli_success(&tii_fix, "fix tab-in-indent");
    assert_eq!(
        fs::read_to_string(p.join("target")).unwrap(),
        "a\n        foo\n"
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // `indent-with-non-tab`
    fs::write(p.join("target"), "a\n        foo\n").expect("write spaces");
    let p_sp = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_sp, "diff-files spaces");
    fs::write(p.join("spaces.patch"), &p_sp.stdout).expect("write spaces.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let iwnt = run_libra_command(
        &[
            "-c",
            "core.whitespace=indent-with-non-tab",
            "apply",
            "--whitespace=error",
            "spaces.patch",
        ],
        p,
    );
    assert_eq!(iwnt.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&iwnt.stderr).contains("indent with spaces."));
    let iwnt_fix = run_libra_command(
        &[
            "-c",
            "core.whitespace=indent-with-non-tab",
            "apply",
            "--whitespace=fix",
            "spaces.patch",
        ],
        p,
    );
    assert_cli_success(&iwnt_fix, "fix indent-with-non-tab");
    assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\n\tfoo\n");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // `cr-at-eol`: default rejects CRLF, `cr-at-eol` allows it.
    fs::write(p.join("target"), "a\nb\r\n").expect("write crlf");
    let p_cr = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_cr, "diff-files crlf");
    fs::write(p.join("crlf.patch"), &p_cr.stdout).expect("write crlf.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let cr_err = run_libra_command(&["apply", "--whitespace=error", "crlf.patch"], p);
    assert_eq!(cr_err.status.code(), Some(128));
    let cr_ok = run_libra_command(
        &[
            "-c",
            "core.whitespace=cr-at-eol",
            "apply",
            "--whitespace=error",
            "--check",
            "crlf.patch",
        ],
        p,
    );
    assert_cli_success(&cr_ok, "-c core.whitespace=cr-at-eol");

    // `blank-at-eof`
    fs::write(p.join("target"), "a\nb\n\n").expect("write eof blank");
    let p_eof = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_eof, "diff-files eof blank");
    fs::write(p.join("eof.patch"), &p_eof.stdout).expect("write eof.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let eof_err = run_libra_command(&["apply", "--whitespace=error", "eof.patch"], p);
    assert_eq!(eof_err.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&eof_err.stderr).contains("new blank line at EOF."));
    let eof_fix = run_libra_command(&["apply", "--whitespace=fix", "eof.patch"], p);
    assert_cli_success(&eof_fix, "apply --whitespace=fix strips blank-at-eof");
    assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\nb\n");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // `.gitattributes` `-whitespace` disables whitespace errors on `target`.
    fs::write(p.join(".gitattributes"), "target -whitespace\n").expect("write .gitattributes");
    let attr_off = run_libra_command(&["apply", "--whitespace=error", "--check", "ws.patch"], p);
    assert_cli_success(&attr_off, ".gitattributes -whitespace");
    fs::remove_file(p.join(".gitattributes")).expect("rm .gitattributes");

    // `t4124` incomplete context line & incomplete line corrected at EOF (NOT errors!).
    fs::write(p.join("target"), "a\nb").expect("write incomplete target");
    assert_cli_success(&run_libra_command(&["add", "target"], p), "add incomplete");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "incomplete", "--no-verify"], p),
        "commit incomplete",
    );

    // 1. Incomplete context line: `a` -> `aa`, trailing `b` (no newline) stays context.
    fs::write(p.join("target"), "aa\nb").expect("edit first line");
    let p_ctx = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_ctx, "diff-files incomplete context");
    fs::write(p.join("incomp_ctx.patch"), &p_ctx.stdout).expect("write incomp_ctx.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let ctx_apply = run_libra_command(&["apply", "--whitespace=error", "incomp_ctx.patch"], p);
    assert_cli_success(&ctx_apply, "t4124 incomplete context line must not error");
    assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "aa\nb");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // 2. Incomplete line corrected at the end: `a\nb` -> `a\nb\n`.
    fs::write(p.join("target"), "a\nb\n").expect("add trailing newline");
    let p_fix_eof = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_fix_eof, "diff-files incomplete corrected");
    fs::write(p.join("incomp_fix.patch"), &p_fix_eof.stdout).expect("write incomp_fix.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let fix_apply = run_libra_command(&["apply", "--whitespace=error", "incomp_fix.patch"], p);
    assert_cli_success(&fix_apply, "t4124 incomplete line corrected must not error");
    assert_eq!(fs::read_to_string(p.join("target")).unwrap(), "a\nb\n");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );

    // 3. Incomplete line with trailing whitespace IS an error (exit 128).
    fs::write(p.join("target"), "a\nb ").expect("add trailing ws to incomplete line");
    let p_incomp_ws = run_libra_command(&["diff-files", "-p", "target"], p);
    assert_cli_success(&p_incomp_ws, "diff-files incomplete trailing ws");
    fs::write(p.join("incomp_ws.patch"), &p_incomp_ws.stdout).expect("write incomp_ws.patch");
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], p),
        "reset",
    );
    let incomp_ws_err = run_libra_command(&["apply", "--whitespace=error", "incomp_ws.patch"], p);
    assert_eq!(
        incomp_ws_err.status.code(),
        Some(128),
        "incomplete line with trailing space must fail exit 128"
    );
    assert!(
        String::from_utf8_lossy(&incomp_ws_err.stderr)
            .contains("error: 1 line adds whitespace errors.")
    );
}

/// GAW-08 AC2 (#755, DEFER-AP-01): full Git C-style quoted-path unescaping in
/// `apply` (octal UTF-8 sequences, `\"`, `\\`, `\t`, rename headers, `--stat -p3`)
/// plus fail-closed exit-128 zero-write rejection of `\000`, malformed octal,
/// invalid UTF-8, CR/LF injection, and octal-obfuscated `../`/`.libra/` escapes.
#[test]
fn gaw08_c_style_quoted_paths_apply_and_rejections() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();

    // 1. Octal-escaped UTF-8 modify + `--stat -p3`.
    std::fs::create_dir_all(p.join("süb/a/b")).expect("mkdir süb/a/b");
    std::fs::write(p.join("süb/a/b/file"), "alpha\n").expect("write süb/a/b/file");
    let utf8_patch = p.join("utf8-octal.patch");
    std::fs::write(
        &utf8_patch,
        concat!(
            "diff --git \"a/s\\303\\274b/a/b/file\" \"b/s\\303\\274b/a/b/file\"\n",
            "--- \"a/s\\303\\274b/a/b/file\"\n",
            "+++ \"b/s\\303\\274b/a/b/file\"\n",
            "@@ -1 +1,2 @@\n",
            " alpha\n",
            "+beta\n",
        ),
    )
    .expect("write utf8-octal.patch");

    let stat = run_libra_command(
        &["apply", "--stat", "-p3", utf8_patch.to_str().expect("path")],
        p,
    );
    assert_cli_success(&stat, "apply --stat -p3 utf8-octal.patch");
    let stat_out = String::from_utf8_lossy(&stat.stdout);
    assert!(stat_out.contains("b/file"), "stat_out:\n{stat_out}");

    assert_cli_success(
        &run_libra_command(&["apply", utf8_patch.to_str().expect("path")], p),
        "apply utf8-octal.patch",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("süb/a/b/file")).expect("read süb/a/b/file"),
        "alpha\nbeta\n"
    );

    // 2. Quoted rename with octal UTF-8 `rename from` / `rename to`.
    let rename_patch = p.join("utf8-rename.patch");
    std::fs::write(
        &rename_patch,
        concat!(
            "diff --git \"a/s\\303\\274b/a/b/file\" \"b/s\\303\\274b/a/b/caf\\303\\251.txt\"\n",
            "similarity index 100%\n",
            "rename from \"s\\303\\274b/a/b/file\"\n",
            "rename to \"s\\303\\274b/a/b/caf\\303\\251.txt\"\n",
        ),
    )
    .expect("write utf8-rename.patch");
    assert_cli_success(
        &run_libra_command(&["apply", rename_patch.to_str().expect("path")], p),
        "apply utf8-rename.patch",
    );
    assert!(!p.join("süb/a/b/file").exists());
    assert_eq!(
        std::fs::read_to_string(p.join("süb/a/b/café.txt")).expect("read café.txt"),
        "alpha\nbeta\n"
    );

    // 3. Paths containing escaped quote `\"`, backslash `\\`, and tab `\t` (Unix filenames).
    #[cfg(unix)]
    {
        for (disk_name, escaped_name) in [
            ("say\"hi\".txt", "say\\\"hi\\\".txt"),
            ("back\\slash.txt", "back\\\\slash.txt"),
            ("col\t1.txt", "col\\t1.txt"),
        ] {
            std::fs::write(p.join(disk_name), "before\n").expect("write special file");
            let special_patch = p.join("special.patch");
            std::fs::write(
                &special_patch,
                format!(
                    "diff --git \"a/{escaped_name}\" \"b/{escaped_name}\"\n\
                     --- \"a/{escaped_name}\"\n\
                     +++ \"b/{escaped_name}\"\n\
                     @@ -1 +1 @@\n\
                     -before\n\
                     +after\n"
                ),
            )
            .expect("write special patch");
            assert_cli_success(
                &run_libra_command(&["apply", special_patch.to_str().expect("path")], p),
                &format!("apply escaped filename {escaped_name}"),
            );
            assert_eq!(
                std::fs::read_to_string(p.join(disk_name)).expect("read special file"),
                "after\n"
            );
        }
    }

    // 4. Fail-closed rejections: exit 128, zero writes.
    std::fs::write(p.join("guard.txt"), "safe\n").expect("write guard");
    for (name, body) in [
        (
            "nul-escape.patch",
            "--- /dev/null\n+++ \"b/bad\\000file\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "bad-utf8.patch",
            "--- /dev/null\n+++ \"b/bad\\377file\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "bad-octal-range.patch",
            "--- /dev/null\n+++ \"b/bad\\400file\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "truncated-octal.patch",
            "--- /dev/null\n+++ \"b/bad\\30\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "unknown-escape.patch",
            "--- /dev/null\n+++ \"b/bad\\qfile\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "octal-parent-escape.patch",
            "--- /dev/null\n+++ \"b/\\056\\056/pwn-octal\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "octal-libra-escape.patch",
            "--- /dev/null\n+++ \"b/\\056libra/pwn-octal\"\n@@ -0,0 +1 @@\n+x\n",
        ),
        (
            "crlf-header-inject.patch",
            "--- /dev/null\n+++ \"b/foo\\n+++ b/guard.txt\"\n@@ -0,0 +1 @@\n+x\n",
        ),
    ] {
        let patch_path = p.join(name);
        std::fs::write(&patch_path, body).expect("write bad patch");
        let out = run_libra_command(&["apply", patch_path.to_str().expect("path")], p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "GAW-08 rejection {name} must exit 128, got {:?}, stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        std::fs::read_to_string(p.join("guard.txt")).expect("read guard"),
        "safe\n"
    );
    assert!(!p.parent().expect("parent").join("pwn-octal").exists());
    assert!(!p.join(".libra/pwn-octal").exists());
}

fn assert_issue1274_create_pair_rejected(patch_name: &str, patch: &str) {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("1"), "source\n").expect("write source");
    assert_cli_success(&run_libra_command(&["add", "1"], p), "add source");
    fs::write(p.join(patch_name), patch).expect("write malformed patch");

    for args in [
        vec!["apply", "--check", patch_name],
        vec!["apply", patch_name],
    ] {
        let index_before = index_snapshot(p);
        let out = run_libra_command(&args, p);
        let mode = args[1];
        assert_eq!(
            out.status.code(),
            Some(128),
            "{mode} must reject {patch_name}; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr
                .lines()
                .any(|line| line == "error: new file 2 depends on old contents"),
            "{mode} must use the Issue diagnostic for {patch_name}; stderr={stderr}"
        );
        assert_eq!(
            fs::read(p.join("1")).expect("read source"),
            b"source\n",
            "{mode} must not modify the source"
        );
        assert!(!p.join("2").exists(), "{mode} must not create target");
        assert_eq!(
            fs::read_to_string(p.join(patch_name)).expect("read patch"),
            patch,
            "{mode} must not modify the input patch"
        );
        assert_eq!(index_snapshot(p), index_before, "{mode} changed index");
    }
}

/// I1274-01 / TC-3094 / t4136#5: creation cannot be combined with a copy pair.
#[test]
fn issue1274_headers_create_copy_rejected() {
    assert_issue1274_create_pair_rejected(
        "create-copy.patch",
        "diff --git a/1 b/2\nnew file mode 100644\ncopy from 1\ncopy to 2\n",
    );
}

/// I1274-01 / TC-3095 / t4136#6: creation cannot be combined with a rename pair.
#[test]
fn issue1274_headers_create_rename_rejected() {
    assert_issue1274_create_pair_rejected(
        "create-rename.patch",
        "diff --git a/1 b/2\nnew file mode 100644\nrename from 1\nrename to 2\n",
    );
}

/// I1274-01: valid creation, copy, and rename checks remain non-writing.
#[test]
fn issue1274_headers_valid_controls() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("1"), "source\n").expect("write source");
    assert_cli_success(&run_libra_command(&["add", "1"], p), "add source");

    for (patch_name, target, patch) in [
        (
            "new-file.patch",
            "new.txt",
            "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n",
        ),
        (
            "copy.patch",
            "copy.txt",
            "diff --git a/1 b/copy.txt\nsimilarity index 100%\ncopy from 1\ncopy to copy.txt\n",
        ),
        (
            "rename.patch",
            "rename.txt",
            "diff --git a/1 b/rename.txt\nsimilarity index 100%\nrename from 1\nrename to rename.txt\n",
        ),
    ] {
        fs::write(p.join(patch_name), patch).expect("write valid patch");
        let index_before = index_snapshot(p);
        let out = run_libra_command(&["apply", "--check", patch_name], p);
        assert_cli_success(&out, patch_name);
        assert_eq!(
            fs::read_to_string(p.join("1")).expect("read source"),
            "source\n",
            "{patch_name} changed source"
        );
        assert!(
            !p.join(target).exists(),
            "{patch_name} --check created {target}"
        );
        assert_eq!(
            index_snapshot(p),
            index_before,
            "{patch_name} changed index"
        );
    }
}

/// I1274-02 / TC-3084 / t4104#23: an insertion generated from an empty file
/// must not apply after that file has advanced to different nonempty content.
#[test]
fn issue1274_context_t4104_two_lines_rejected() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("file"), "").expect("write empty file");
    assert_cli_success(&run_libra_command(&["add", "file"], p), "add empty file");
    fs::write(p.join("file"), "aaa\n").expect("write aaa");

    let diff = run_libra_command(&["diff"], p);
    assert_cli_success(&diff, "generate t4104 two-lines patch");
    let patch_text = String::from_utf8_lossy(&diff.stdout);
    assert!(
        patch_text.contains("@@ -0,0 +1 @@\n+aaa\n"),
        "unexpected t4104 fixture:\n{patch_text}"
    );
    fs::write(p.join("t4104.patch"), &diff.stdout).expect("write t4104 patch");

    // The same insertion remains valid for the empty base it was generated from.
    fs::write(p.join("file"), "").expect("restore empty file");
    let empty_index = index_snapshot(p);
    let empty_base = run_libra_command(&["apply", "--check", "t4104.patch"], p);
    assert_cli_success(&empty_base, "empty-base insertion check");
    assert_eq!(
        fs::read_to_string(p.join("file")).expect("read empty base"),
        ""
    );
    assert_eq!(
        index_snapshot(p),
        empty_index,
        "empty-base check wrote index"
    );

    // Advance both index and worktree through aaa to bbb, as in t4104#23.
    fs::write(p.join("file"), "aaa\n").expect("restore aaa");
    assert_cli_success(&run_libra_command(&["add", "file"], p), "add aaa");
    fs::write(p.join("file"), "bbb\n").expect("write bbb");
    assert_cli_success(&run_libra_command(&["add", "file"], p), "add bbb");

    for (mode, args) in [
        ("check", vec!["apply", "--check", "t4104.patch"]),
        ("apply", vec!["apply", "t4104.patch"]),
    ] {
        let index_before = index_snapshot(p);
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "stale t4104 patch must make {mode} exit 1; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("patch does not apply to 'file'"),
            "{mode} must report the stale file; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read_to_string(p.join("file")).expect("read bbb"),
            "bbb\n",
            "{mode} modified the stale worktree file"
        );
        assert_eq!(index_snapshot(p), index_before, "{mode} changed index");
    }

    // A normal insertion at a nonzero old position is outside the narrow guard.
    fs::write(
        p.join("ordinary-insert.patch"),
        "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1,0 +2 @@\n+middle\n",
    )
    .expect("write ordinary insertion");
    let index_before = index_snapshot(p);
    let ordinary = run_libra_command(&["apply", "--check", "ordinary-insert.patch"], p);
    assert_cli_success(&ordinary, "ordinary nonzero-position insertion");
    assert_eq!(
        fs::read_to_string(p.join("file")).expect("read file after insertion check"),
        "bbb\n"
    );
    assert_eq!(
        index_snapshot(p),
        index_before,
        "ordinary insertion check wrote index"
    );
}

/// I1274-02 / DFP-22: an ordinary no-index cross-path check remains successful
/// and non-writing when the destination is absent.
#[test]
fn issue1274_context_no_index_check_control() {
    let repo = init_repo();
    let p = repo.path();
    fs::write(p.join("pre"), "before\n").expect("write pre");
    assert_cli_success(&run_libra_command(&["add", "pre"], p), "add pre");
    fs::write(
        p.join("cross-path.patch"),
        "diff --git a/pre b/post\n--- a/pre\n+++ b/post\n@@ -1 +1 @@\n-before\n+after\n",
    )
    .expect("write cross-path patch");

    let index_before = index_snapshot(p);
    let out = run_libra_command(&["apply", "--check", "cross-path.patch"], p);
    assert_cli_success(&out, "no-index cross-path check");
    assert_eq!(
        fs::read_to_string(p.join("pre")).expect("read pre"),
        "before\n"
    );
    assert!(!p.join("post").exists(), "check created post");
    assert_eq!(index_snapshot(p), index_before, "check changed index");
}
