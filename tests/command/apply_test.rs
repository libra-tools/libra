//! Integration tests for `libra apply --check`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use serial_test::serial;
use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, parse_json_stdout, run_libra_command, run_libra_command_with_stdin,
};

fn init_repo() -> TempDir {
    let repo = tempdir().unwrap();
    assert!(run_libra_command(&["init"], repo.path()).status.success());
    repo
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
