//! Integration tests for `libra mktree` (`DFP-07` / `#809`).

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use tempfile::tempdir;

use super::{assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command};

fn run_libra_with_stdin(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env("LIBRA_TEST", "1")
        .env_remove("LIBRA_ERROR_JSON")
        .env_remove("LIBRA_FINE_EXIT_CODES")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write stdin");
    }
    child.wait_with_output().expect("wait libra")
}

fn run_git_with_stdin(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    let mut child = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).expect("write git stdin");
    }
    child.wait_with_output().expect("wait git")
}

#[test]
fn mktree_roundtrip_ls_tree_quoted_z_and_batch() {
    let libra_dir = tempdir().expect("libra tempdir");
    let git_dir = tempdir().expect("git tempdir");
    let lp = libra_dir.path();
    let gp = git_dir.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        run_git_with_stdin(&["init", "-q"], gp, b"")
            .status
            .success()
    );

    let b1_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"hello\n");
    assert_cli_success(&b1_l, "hash-object b1");
    let b1 = String::from_utf8_lossy(&b1_l.stdout).trim().to_string();

    let b2_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"world\n");
    assert_cli_success(&b2_l, "hash-object b2");
    let b2 = String::from_utf8_lossy(&b2_l.stdout).trim().to_string();

    let b1_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"hello\n");
    assert!(b1_g.status.success());
    let b2_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"world\n");
    assert!(b2_g.status.success());
    assert_eq!(b1, String::from_utf8_lossy(&b1_g.stdout).trim());
    assert_eq!(b2, String::from_utf8_lossy(&b2_g.stdout).trim());

    // 1. Standard input with out-of-order entries + C-quoted path containing tab.
    let spec = format!("100644 blob {b2}\tz.txt\n100644 blob {b1}\t\"a\\tb\"\n");
    let t_l = run_libra_with_stdin(&["mktree"], lp, spec.as_bytes());
    assert_cli_success(&t_l, "libra mktree");
    let t_g = run_git_with_stdin(&["mktree"], gp, spec.as_bytes());
    assert!(t_g.status.success());
    assert_eq!(
        String::from_utf8_lossy(&t_l.stdout),
        String::from_utf8_lossy(&t_g.stdout),
        "mktree OID must match Git byte-for-byte (including canonical sorting and C-unquoting)"
    );

    // 2. Roundtrip with `ls-tree -z` -> `mktree -z`.
    let tree_oid = String::from_utf8_lossy(&t_l.stdout).trim().to_string();
    let ls_z = run_libra_command(&["ls-tree", "-z", &tree_oid], lp);
    assert_cli_success(&ls_z, "ls-tree -z");
    let t_z = run_libra_with_stdin(&["mktree", "-z"], lp, &ls_z.stdout);
    assert_cli_success(&t_z, "mktree -z");
    assert_eq!(String::from_utf8_lossy(&t_z.stdout).trim(), tree_oid);

    // 3. Empty stdin produces the canonical empty tree (`4b825dc642cb6eb9a060e54bf8d69288fbee4904`).
    let empty_l = run_libra_with_stdin(&["mktree"], lp, b"");
    let empty_g = run_git_with_stdin(&["mktree"], gp, b"");
    assert_cli_success(&empty_l, "mktree empty");
    assert!(empty_g.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty_l.stdout),
        String::from_utf8_lossy(&empty_g.stdout)
    );

    // 4. `--batch` with blank line (empty tree) + two trees, and `-z --batch`.
    let batch_in = format!("\n100644 blob {b1}\ta\n\n100644 blob {b2}\tb\n");
    let batch_l = run_libra_with_stdin(&["mktree", "--batch"], lp, batch_in.as_bytes());
    let batch_g = run_git_with_stdin(&["mktree", "--batch"], gp, batch_in.as_bytes());
    assert_cli_success(&batch_l, "mktree --batch");
    assert!(batch_g.status.success());
    assert_eq!(
        String::from_utf8_lossy(&batch_l.stdout),
        String::from_utf8_lossy(&batch_g.stdout)
    );

    let mut batch_z_in = Vec::new();
    batch_z_in
        .extend_from_slice(format!("100644 blob {b1}\ta\0\0100644 blob {b2}\tb\0").as_bytes());
    let bz_l = run_libra_with_stdin(&["mktree", "-z", "--batch"], lp, &batch_z_in);
    let bz_g = run_git_with_stdin(&["mktree", "-z", "--batch"], gp, &batch_z_in);
    assert_cli_success(&bz_l, "mktree -z --batch");
    assert!(bz_g.status.success());
    assert_eq!(
        String::from_utf8_lossy(&bz_l.stdout),
        String::from_utf8_lossy(&bz_g.stdout)
    );

    // 5. `--missing` accepts absent blob OIDs while default fails with exit 128.
    let missing_spec = "100644 blob 1111111111111111111111111111111111111111\tghost\n";
    let fail_missing = run_libra_with_stdin(&["mktree"], lp, missing_spec.as_bytes());
    assert_eq!(fail_missing.status.code(), Some(128));
    let ok_missing_l = run_libra_with_stdin(&["mktree", "--missing"], lp, missing_spec.as_bytes());
    let ok_missing_g = run_git_with_stdin(&["mktree", "--missing"], gp, missing_spec.as_bytes());
    assert_cli_success(&ok_missing_l, "mktree --missing");
    assert!(ok_missing_g.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ok_missing_l.stdout),
        String::from_utf8_lossy(&ok_missing_g.stdout)
    );

    // 6. `--json` envelope output.
    let json_out = run_libra_with_stdin(&["--json", "mktree"], lp, spec.as_bytes());
    assert_cli_success(&json_out, "libra --json mktree");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid mktree json");
    assert_eq!(parsed["data"]["tree"], tree_oid);
}

#[test]
fn mktree_supports_sha256_and_rejects_invalid_entries() {
    let dir = tempdir().expect("sha256 tempdir");
    let root = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "--object-format", "sha256"], root),
        "init sha256",
    );
    configure_identity_via_cli(root);
    fs::write(root.join("f.txt"), "sha256 content\n").expect("write f.txt");
    let blob_out = run_libra_with_stdin(&["hash-object", "-w", "f.txt"], root, b"");
    assert_cli_success(&blob_out, "hash-object sha256");
    let oid = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();
    assert_eq!(oid.len(), 64, "SHA-256 OID must be 64 hex chars");

    let spec = format!("100644 blob {oid}\tf.txt\n");
    let out = run_libra_with_stdin(&["mktree"], root, spec.as_bytes());
    assert_cli_success(&out, "mktree sha256");
    let tree_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(tree_oid.len(), 64, "SHA-256 tree OID must be 64 hex chars");

    // Reject duplicate entry name, nested path, and mode/type mismatch.
    let dup = format!("100644 blob {oid}\tf.txt\n100644 blob {oid}\tf.txt\n");
    assert_eq!(
        run_libra_with_stdin(&["mktree"], root, dup.as_bytes())
            .status
            .code(),
        Some(128)
    );
    let nested = format!("100644 blob {oid}\tdir/f.txt\n");
    assert_eq!(
        run_libra_with_stdin(&["mktree"], root, nested.as_bytes())
            .status
            .code(),
        Some(128)
    );
    let wrong_type = format!("040000 tree {oid}\tsub\n");
    assert_eq!(
        run_libra_with_stdin(&["mktree"], root, wrong_type.as_bytes())
            .status
            .code(),
        Some(128)
    );
}

#[test]
fn mktree_z_preserves_non_utf8_paths_and_all_entry_modes_matching_git() {
    let libra_dir = tempdir().expect("libra tempdir");
    let git_dir = tempdir().expect("git tempdir");
    let lp = libra_dir.path();
    let gp = git_dir.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(
        run_git_with_stdin(&["init", "-q"], gp, b"")
            .status
            .success()
    );

    let b1_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"hello\n");
    assert_cli_success(&b1_l, "libra hash-object b1");
    let b1 = String::from_utf8_lossy(&b1_l.stdout).trim().to_string();
    let b1_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"hello\n");
    assert!(b1_g.status.success());
    assert_eq!(b1, String::from_utf8_lossy(&b1_g.stdout).trim());

    let link_l = run_libra_with_stdin(&["hash-object", "-w", "--stdin"], lp, b"target");
    assert_cli_success(&link_l, "libra hash-object link");
    let link_oid = String::from_utf8_lossy(&link_l.stdout).trim().to_string();
    let link_g = run_git_with_stdin(&["hash-object", "-w", "--stdin"], gp, b"target");
    assert!(link_g.status.success());
    assert_eq!(link_oid, String::from_utf8_lossy(&link_g.stdout).trim());

    let sub_spec = format!("100644 blob {b1}\tinner.txt\n");
    let sub_l = run_libra_with_stdin(&["mktree"], lp, sub_spec.as_bytes());
    assert_cli_success(&sub_l, "libra mktree sub");
    let sub_oid = String::from_utf8_lossy(&sub_l.stdout).trim().to_string();
    let sub_g = run_git_with_stdin(&["mktree"], gp, sub_spec.as_bytes());
    assert!(sub_g.status.success());
    assert_eq!(sub_oid, String::from_utf8_lossy(&sub_g.stdout).trim());

    let fake_commit = "1111111111111111111111111111111111111111";

    // Mix all five Git tree entry modes (subtree 040000 -> serialized as 40000,
    // regular blob, executable blob, symlink, gitlink) plus a raw non-UTF-8 path.
    let mut spec = Vec::new();
    spec.extend_from_slice(format!("040000 tree {sub_oid}\tsubdir\0").as_bytes());
    spec.extend_from_slice(format!("100644 blob {b1}\tfile.txt\0").as_bytes());
    spec.extend_from_slice(format!("100755 blob {b1}\texec.sh\0").as_bytes());
    spec.extend_from_slice(format!("120000 blob {link_oid}\tsymlink\0").as_bytes());
    spec.extend_from_slice(format!("160000 commit {fake_commit}\tgitlink\0").as_bytes());
    spec.extend_from_slice(format!("100644 blob {b1}\t").as_bytes());
    spec.extend_from_slice(b"bad\xffname\0");

    let l_out = run_libra_with_stdin(&["mktree", "-z"], lp, &spec);
    assert_cli_success(&l_out, "libra mktree -z non-utf8 + all modes");
    let g_out = run_git_with_stdin(&["mktree", "-z"], gp, &spec);
    assert!(g_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_out.stdout),
        String::from_utf8_lossy(&g_out.stdout),
        "mktree -z with non-UTF-8 path and all entry modes must produce exact Git SHA-1 tree OID"
    );

    // Non-`-z` C-quoted octal non-UTF-8 filename must also match Git byte-for-byte.
    let quoted_spec = format!("100644 blob {b1}\t\"bad\\377name\"\n");
    let l_q = run_libra_with_stdin(&["mktree"], lp, quoted_spec.as_bytes());
    assert_cli_success(&l_q, "libra mktree C-quoted non-utf8");
    let g_q = run_git_with_stdin(&["mktree"], gp, quoted_spec.as_bytes());
    assert!(g_q.status.success());
    assert_eq!(
        String::from_utf8_lossy(&l_q.stdout),
        String::from_utf8_lossy(&g_q.stdout),
        "mktree with C-quoted octal non-UTF-8 path must match Git"
    );
}
