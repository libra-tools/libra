//! Integration tests for `libra sparse-checkout` (`CSR2-01` / `#551` & `CFP-17` / `#756`).
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::fs;

use super::*;

#[test]
fn sparse_checkout_cone_lifecycle_init_set_add_list_reapply_disable() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("dir1/nested")).expect("mkdir dir1/nested");
    fs::create_dir_all(p.join("dir2")).expect("mkdir dir2");
    fs::create_dir_all(p.join("dir3")).expect("mkdir dir3");
    fs::write(p.join("root.txt"), "root\n").expect("write root");
    fs::write(p.join("dir1/a.txt"), "a\n").expect("write a");
    fs::write(p.join("dir1/nested/n.txt"), "n\n").expect("write n");
    fs::write(p.join("dir2/b.txt"), "b\n").expect("write b");
    fs::write(p.join("dir3/c.txt"), "c\n").expect("write c");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );

    // 1. `sparse-checkout init --cone`: root files stay, subdirs pruned.
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "init", "--cone"], p),
        "sparse-checkout init --cone",
    );
    assert!(p.join("root.txt").is_file());
    assert!(!p.join("dir1").exists());
    assert!(!p.join("dir2").exists());
    assert!(!p.join("dir3").exists());
    assert!(super::skip_worktree_set(p, "dir1/a.txt"));
    assert!(!super::skip_worktree_set(p, "root.txt"));

    // 2. `sparse-checkout set dir1`: materializes `dir1/` recursively.
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "set", "dir1"], p),
        "sparse-checkout set dir1",
    );
    assert!(p.join("root.txt").is_file());
    assert!(p.join("dir1/a.txt").is_file());
    assert!(p.join("dir1/nested/n.txt").is_file());
    assert!(!p.join("dir2").exists());
    assert!(!super::skip_worktree_set(p, "dir1/a.txt"));
    assert!(super::skip_worktree_set(p, "dir2/b.txt"));

    // 3. `sparse-checkout add dir2` + `list` (text and `--json`).
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "add", "dir2"], p),
        "sparse-checkout add dir2",
    );
    assert!(p.join("dir2/b.txt").is_file());
    let list_out = run_libra_command(&["sparse-checkout", "list"], p);
    assert_cli_success(&list_out, "sparse-checkout list");
    let list_text = String::from_utf8_lossy(&list_out.stdout);
    let listed: Vec<&str> = list_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(listed, vec!["dir1", "dir2"]);

    let json_list = run_libra_command(&["--json", "sparse-checkout", "list"], p);
    assert_cli_success(&json_list, "--json sparse-checkout list");
    let parsed = parse_json_stdout(&json_list);
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["cone"], true);

    // 4. Dirty file preservation: modify `dir2/b.txt`, then narrow cone to `dir1` ->
    // `dir2/b.txt` must NOT be deleted because it has uncommitted edits!
    fs::write(p.join("dir2/b.txt"), "dirty-b\n").expect("modify dir2/b.txt");
    let narrow = run_libra_command(&["sparse-checkout", "set", "dir1"], p);
    assert_cli_success(&narrow, "sparse-checkout set dir1 with dirty dir2/b.txt");
    assert_eq!(
        fs::read_to_string(p.join("dir2/b.txt")).expect("dirty dir2/b.txt must survive"),
        "dirty-b\n"
    );

    // Clean `dir2/b.txt` back to HEAD content and `reapply` -> now pruned safely.
    fs::write(p.join("dir2/b.txt"), "b\n").expect("restore clean dir2/b.txt");
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "reapply"], p),
        "sparse-checkout reapply",
    );
    assert!(!p.join("dir2/b.txt").exists());
    assert!(super::skip_worktree_set(p, "dir2/b.txt"));

    // 5. `sparse-checkout disable`: rematerializes all files and turns off `core.sparseCheckout`.
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "disable"], p),
        "sparse-checkout disable",
    );
    assert!(p.join("dir1/a.txt").is_file());
    assert!(p.join("dir2/b.txt").is_file());
    assert!(p.join("dir3/c.txt").is_file());
    assert!(!super::skip_worktree_set(p, "dir3/c.txt"));
    let cfg = run_libra_command(&["config", "get", "core.sparseCheckout"], p);
    assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "false");
}

#[test]
fn sparse_checkout_no_cone_stdin_and_check_rules() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("src")).expect("mkdir src");
    fs::create_dir_all(p.join("docs")).expect("mkdir docs");
    fs::write(p.join("README.md"), "readme\n").expect("write readme");
    fs::write(p.join("src/lib.rs"), "lib\n").expect("write lib");
    fs::write(p.join("src/secret.txt"), "secret\n").expect("write secret");
    fs::write(p.join("docs/guide.md"), "guide\n").expect("write guide");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );

    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "init", "--no-cone"], p),
        "init --no-cone",
    );
    assert_cli_success(
        &run_libra_command_with_stdin(
            &["sparse-checkout", "set", "--no-cone", "--stdin"],
            p,
            "*.md\nsrc/\n!src/secret.txt\n",
        ),
        "set --no-cone --stdin",
    );

    assert!(p.join("README.md").is_file());
    assert!(p.join("docs/guide.md").is_file());
    assert!(p.join("src/lib.rs").is_file());
    assert!(!p.join("src/secret.txt").exists());

    // `check-rules` evaluates candidate paths against active rules.
    let check = run_libra_command_with_stdin(
        &["sparse-checkout", "check-rules"],
        p,
        "README.md\ndocs/guide.md\nsrc/lib.rs\nsrc/secret.txt\nother/skip.txt\n",
    );
    assert_cli_success(&check, "sparse-checkout check-rules");
    assert_eq!(
        String::from_utf8_lossy(&check.stdout),
        "README.md\ndocs/guide.md\nsrc/lib.rs\n"
    );

    // `check-rules --cone --rules-file <file> -z` works without modifying repo rules.
    let rules_file = p.join("custom.rules");
    fs::write(&rules_file, "/*\n!/*/\n/docs/\n").expect("write custom rules");
    let check_file = run_libra_command_with_stdin(
        &[
            "sparse-checkout",
            "check-rules",
            "--cone",
            "--rules-file",
            rules_file.to_str().unwrap(),
            "-z",
        ],
        p,
        "README.md\0docs/guide.md\0src/lib.rs\0",
    );
    assert_cli_success(&check_file, "sparse-checkout check-rules --rules-file -z");
    assert_eq!(check_file.stdout, b"README.md\0docs/guide.md\0");
}

/// CSR2-01 AC4 (`t3705#16` / `TC-0034`): end-to-end `sparse-checkout init --no-cone`,
/// `sparse-checkout set a`, `add` / `add --chmod=+x` / `add --renormalize` refusal on
/// outside path `b`, `--sparse` success, and `sparse-checkout disable`.
#[test]
fn sparse_checkout_t3705_tc0034_end_to_end() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("a"), "alpha\n").expect("write a");
    fs::write(p.join("tracked_out"), "out\n").expect("write tracked_out");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );

    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "init", "--no-cone"], p),
        "sparse-checkout init --no-cone",
    );
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "set", "a"], p),
        "sparse-checkout set a",
    );
    assert!(p.join("a").is_file());
    assert!(!p.join("tracked_out").exists());

    fs::write(p.join("b"), "outside-b\n").expect("write b");
    for argv in [
        &["add", "b"][..],
        &["add", "--chmod=+x", "b"][..],
        &["add", "--renormalize", "tracked_out"][..],
    ] {
        let out = run_libra_command(argv, p);
        assert_eq!(out.status.code(), Some(1), "{argv:?} must exit 1");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("outside of your sparse-checkout definition")
        );
    }

    assert_cli_success(
        &run_libra_command(&["add", "--sparse", "--chmod=+x", "b"], p),
        "add --sparse --chmod=+x b",
    );
    assert_cli_success(
        &run_libra_command(&["add", "--sparse", "--renormalize", "b"], p),
        "add --sparse --renormalize b",
    );
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "disable"], p),
        "sparse-checkout disable",
    );
    assert!(p.join("tracked_out").is_file());
}

/// CFP-17 AC1–AC4 (`t6421#2` / `TC-0734`): full upstream sequence with
/// `clone --filter=blob:none --sparse` -> `checkout -q origin/A` ->
/// `GIT_TRACE2_PERF` `merge -c merge.directoryRenames=true --no-stat --no-progress origin/B-dir`.
#[test]
fn sparse_partial_clone_checkout_origin_a_and_merge_t6421_2() {
    let source = tempdir().expect("source");
    let sp = source.path();
    assert_cli_success(&run_libra_command(&["init"], sp), "init source");
    configure_identity_via_cli(sp);

    fs::create_dir_all(sp.join("dir/subdir")).expect("mkdir dir/subdir");
    fs::write(sp.join("dir/Makefile_TOP_O"), "TOP_O\n").expect("write TOP_O");
    fs::write(sp.join("dir/subdir/Makefile_SUB_O"), "SUB_O\n").expect("write SUB_O");
    fs::write(sp.join("dir/e_O"), "e_O\n").expect("write e_O");
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "add O");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "O", "--no-verify"], sp),
        "commit O",
    );
    assert_cli_success(&run_libra_command(&["branch", "A"], sp), "branch A");
    assert_cli_success(&run_libra_command(&["branch", "B-dir"], sp), "branch B-dir");

    assert_cli_success(&run_libra_command(&["switch", "A"], sp), "switch A");
    fs::rename(sp.join("dir"), sp.join("folder")).expect("rename dir->folder");
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "add A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], sp),
        "commit A",
    );

    assert_cli_success(&run_libra_command(&["switch", "B-dir"], sp), "switch B-dir");
    for name in ["newfile.java", "newfile.scala", "newfile.groovy"] {
        fs::write(sp.join("dir/subdir").join(name), format!("{name}\n")).expect("write newfile");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "add B-dir");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B-dir", "--no-verify"], sp),
        "commit B-dir",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], sp), "switch main");

    let root = tempdir().expect("dest root");
    let dest = root.path().join("objects-dir");
    let url = format!("file://{}", sp.display());
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--filter=blob:none",
                "--sparse",
                &url,
                dest.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --filter=blob:none --sparse",
    );
    configure_identity_via_cli(&dest);
    let _ = run_libra_command(&["config", "set", "commit.gpgSign", "false"], &dest);
    let _ = run_libra_command(&["config", "set", "vault.signing", "false"], &dest);

    // CFP-17 AC1: `checkout -q origin/A` inside sparse partial clone succeeds without
    // fetching out-of-cone blobs or failing with LBR-UNSUPPORTED-001!
    let co_a = run_libra_command(&["checkout", "-q", "origin/A"], &dest);
    assert_cli_success(&co_a, "checkout -q origin/A in sparse partial clone");
    assert!(!dest.join("folder").exists(), "folder/ stays out of cone");

    // CFP-17 AC2 & AC3: merge with GIT_TRACE2_PERF emits `fetch_count:6` in 1 batch!
    let trace_path = root.path().join("t6421-2-perf.log");
    let merge = run_libra_command_with_env(
        &[
            "-c",
            "merge.directoryRenames=true",
            "merge",
            "--no-stat",
            "--no-progress",
            "origin/B-dir",
        ],
        &dest,
        &[("GIT_TRACE2_PERF", trace_path.to_str().unwrap())],
    );
    assert_cli_success(&merge, "t6421#2 sparse partial merge origin/B-dir");

    let trace = fs::read_to_string(&trace_path).expect("read perf trace");
    assert!(
        trace.contains("..fetch_count:6"),
        "expected fetch_count:6 in GIT_TRACE2_PERF:\n{trace}"
    );
    let ls =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-t"], &dest).stdout).to_string();
    for name in ["newfile.java", "newfile.scala", "newfile.groovy"] {
        assert!(
            ls.contains(&format!("S folder/subdir/{name}")),
            "expected S folder/subdir/{name} in ls-files -t:\n{ls}"
        );
    }
}

#[cfg(unix)]
#[test]
fn sparse_checkout_refuses_symlinked_ancestor_without_writing_or_pruning_outside() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::create_dir_all(p.join("dir1/nested")).expect("mkdir dir1/nested");
    fs::write(p.join("root.txt"), "root\n").expect("write root");
    fs::write(p.join("dir1/a.txt"), "a\n").expect("write a");
    fs::write(p.join("dir1/nested/b.txt"), "b\n").expect("write b");
    fs::write(p.join("dir1/run.sh"), "#!/bin/sh\necho ok\n").expect("write run.sh");
    fs::set_permissions(p.join("dir1/run.sh"), fs::Permissions::from_mode(0o755))
        .expect("chmod run.sh");
    symlink("a.txt", p.join("dir1/link.txt")).expect("symlink link.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );

    // Narrow to root-only cone: `dir1/` is pruned.
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "init", "--cone"], p),
        "sparse-checkout init --cone",
    );
    assert!(!p.join("dir1").exists());
    assert!(super::skip_worktree_set(p, "dir1/a.txt"));

    // Replace `dir1` with a symlink pointing outside the worktree.
    let outside = tempdir().expect("outside dir");
    let sentinel = outside.path().join("sentinel.txt");
    fs::write(&sentinel, "do-not-touch\n").expect("write sentinel");
    symlink(outside.path(), p.join("dir1")).expect("symlink dir1 -> outside");

    // 1. Expanding the cone (`set dir1`) MUST fail closed without writing inside `outside`.
    let set_out = run_libra_command(&["sparse-checkout", "set", "dir1"], p);
    assert!(
        !set_out.status.success(),
        "sparse-checkout set across symlinked ancestor must fail closed; stdout={} stderr={}",
        String::from_utf8_lossy(&set_out.stdout),
        String::from_utf8_lossy(&set_out.stderr)
    );
    assert!(
        !outside.path().join("a.txt").exists(),
        "must not materialize file through symlinked ancestor"
    );
    assert!(
        !outside.path().join("nested").exists(),
        "must not create subdirectory through symlinked ancestor"
    );
    assert_eq!(
        fs::read_to_string(&sentinel).expect("read sentinel"),
        "do-not-touch\n"
    );

    // 2. Disabling sparse-checkout across symlinked ancestor MUST also fail closed.
    let disable_out = run_libra_command(&["sparse-checkout", "disable"], p);
    assert!(
        !disable_out.status.success(),
        "sparse-checkout disable across symlinked ancestor must fail closed"
    );
    assert!(!outside.path().join("a.txt").exists());

    // 3. Pruning (`set` root-only / `reapply`) when `outside/a.txt` exists with matching content
    // MUST fail closed without unlinking `outside/a.txt`!
    fs::write(outside.path().join("a.txt"), "a\n").expect("write outside a.txt");
    let reapply_out = run_libra_command(&["sparse-checkout", "set"], p);
    assert!(
        !reapply_out.status.success(),
        "sparse-checkout prune across symlinked ancestor must fail closed"
    );
    assert_eq!(
        fs::read_to_string(outside.path().join("a.txt")).expect("outside a.txt must survive"),
        "a\n"
    );

    // 4. After removing the malicious symlink, `set dir1` materializes regular, executable,
    // and tracked symlink entries safely via pinned directory fds.
    fs::remove_file(p.join("dir1")).expect("remove dir1 symlink");
    assert_cli_success(
        &run_libra_command(&["sparse-checkout", "set", "dir1"], p),
        "sparse-checkout set dir1 after removing symlink",
    );
    assert_eq!(
        fs::read_to_string(p.join("dir1/a.txt")).expect("read a.txt"),
        "a\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("dir1/nested/b.txt")).expect("read nested/b.txt"),
        "b\n"
    );
    let exec_mode = fs::metadata(p.join("dir1/run.sh"))
        .expect("stat run.sh")
        .permissions()
        .mode();
    assert_ne!(
        exec_mode & 0o111,
        0,
        "executable bit must be preserved on materialized file"
    );
    let link_meta = fs::symlink_metadata(p.join("dir1/link.txt")).expect("lstat link.txt");
    assert!(
        link_meta.file_type().is_symlink(),
        "tracked symlink must be materialized as symlink"
    );
    assert_eq!(
        fs::read_link(p.join("dir1/link.txt")).expect("readlink link.txt"),
        std::path::PathBuf::from("a.txt")
    );
}
