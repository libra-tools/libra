//! Integration tests for `libra checkout-index` (`#1052` `TC-2586`).

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Output, Stdio},
};

use tempfile::tempdir;

use super::{
    assert_cli_success, create_committed_repo_via_cli, create_committed_repo_with_format,
    libra_stdout, mark_skip_worktree, parse_json_stdout, run_libra_command,
};

fn run_libra_with_stdin_bytes(args: &[&str], cwd: &Path, stdin_bytes: &[u8]) -> Output {
    let mut child = super::base_libra_command(args, cwd)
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

#[test]
fn checkout_index_all_force_nocreate_quiet_and_modes() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Stage executable, nested file, symlink (Unix), and gitlink.
    let blob_a = libra_stdout(&["rev-parse", "HEAD:tracked.txt"], root)
        .trim()
        .to_string();
    let head_commit = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();

    let link_target_out =
        run_libra_with_stdin_bytes(&["hash-object", "-w", "--stdin"], root, b"../tracked.txt");
    assert_cli_success(&link_target_out, "hash-object link target");
    let link_oid = String::from_utf8_lossy(&link_target_out.stdout)
        .trim()
        .to_string();

    let index_spec = format!(
        "100755 {blob_a}\tbin/run.sh\n\
         100644 {blob_a}\tsub/nested.txt\n\
         120000 {link_oid}\tsub/link\n\
         160000 {head_commit}\tsubmod\n"
    );
    let ui = run_libra_with_stdin_bytes(
        &["update-index", "--index-info"],
        root,
        index_spec.as_bytes(),
    );
    assert_cli_success(&ui, "update-index --index-info");

    // 1. No-args is a clean no-op.
    assert_cli_success(
        &run_libra_command(&["checkout-index"], root),
        "no-args noop",
    );

    // 2. `-n` skips absent files without creating them.
    let n_out = run_libra_command(&["checkout-index", "-n", "bin/run.sh"], root);
    assert_cli_success(&n_out, "checkout-index -n absent");
    assert!(!root.join("bin/run.sh").exists());

    // 3. `-a` creates missing files, dirs, symlinks, executable bit, and gitlink dir,
    //    but refuses to overwrite existing `tracked.txt` without `-f` (exit 1).
    fs::write(root.join("tracked.txt"), "dirty\n").expect("dirty tracked.txt");
    let a_out = run_libra_command(&["checkout-index", "-a"], root);
    assert_eq!(a_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&a_out.stderr).contains("tracked.txt already exists, no checkout"),
        "stderr={}",
        String::from_utf8_lossy(&a_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "dirty\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("sub/nested.txt")).unwrap(),
        "tracked\n"
    );
    assert!(root.join("submod").is_dir());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.join("bin/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "100755 must set executable bit");
        let link_meta = fs::symlink_metadata(root.join("sub/link")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(root.join("sub/link")).unwrap(),
            Path::new("../tracked.txt")
        );
    }

    // 4. `-q` suppresses stderr on existing file and missing cache entry while keeping exit 1.
    let q_exist = run_libra_command(&["checkout-index", "-q", "tracked.txt"], root);
    assert_eq!(q_exist.status.code(), Some(1));
    assert!(q_exist.stderr.is_empty());

    let missing = run_libra_command(&["checkout-index", "no-such.txt"], root);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("is not in the cache"));

    let q_missing = run_libra_command(&["checkout-index", "-q", "no-such.txt"], root);
    assert_eq!(q_missing.status.code(), Some(1));
    assert!(q_missing.stderr.is_empty());

    // 5. `-n -f` overwrites existing file.
    let nf_out = run_libra_command(&["checkout-index", "-n", "-f", "tracked.txt"], root);
    assert_cli_success(&nf_out, "checkout-index -n -f");
    assert_eq!(
        fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "tracked\n"
    );
}

#[test]
fn checkout_index_prefix_dir_and_string_prefix_and_subdir() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("sub/in.txt"), "inside\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "sub/in.txt"], root),
        "add sub/in.txt",
    );

    // 1. Trailing-slash directory prefix inside worktree.
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-a", "--prefix=out/"], root),
        "checkout-index --prefix=out/",
    );
    assert_eq!(
        fs::read_to_string(root.join("out/tracked.txt")).unwrap(),
        "tracked\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("out/sub/in.txt")).unwrap(),
        "inside\n"
    );

    // 2. Non-trailing-slash string prefix (`--prefix=pre-`).
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-a", "--prefix=pre-"], root),
        "checkout-index --prefix=pre-",
    );
    assert_eq!(
        fs::read_to_string(root.join("pre-tracked.txt")).unwrap(),
        "tracked\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("pre-sub/in.txt")).unwrap(),
        "inside\n"
    );

    // 3. External absolute prefix directory.
    let ext = tempdir().expect("external prefix dir");
    let ext_arg = format!("{}/", ext.path().display());
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-a", "--prefix", &ext_arg], root),
        "checkout-index external prefix",
    );
    assert_eq!(
        fs::read_to_string(ext.path().join("tracked.txt")).unwrap(),
        "tracked\n"
    );

    // 4. Running from subdirectory resolves relative path and scopes `-a` (even with `--prefix`).
    fs::remove_file(root.join("tracked.txt")).unwrap();
    fs::remove_file(root.join("sub/in.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-a"], &root.join("sub")),
        "subdir -a",
    );
    assert!(root.join("sub/in.txt").exists());
    assert!(
        !root.join("tracked.txt").exists(),
        "subdir `-a` must scope to files beneath cwd"
    );
    assert_cli_success(
        &run_libra_command(
            &["checkout-index", "--prefix=subout/", "-a"],
            &root.join("sub"),
        ),
        "subdir --prefix -a",
    );
    assert_eq!(
        fs::read_to_string(root.join("subout/sub/in.txt")).unwrap(),
        "inside\n"
    );
    assert!(
        !root.join("subout/tracked.txt").exists(),
        "subdir `--prefix -a` must scope to files beneath cwd"
    );
}

#[test]
fn checkout_index_stages_temp_and_nul_delimiter() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let b1 = String::from_utf8_lossy(
        &run_libra_with_stdin_bytes(&["hash-object", "-w", "--stdin"], root, b"stage1\n").stdout,
    )
    .trim()
    .to_string();
    let b2 = String::from_utf8_lossy(
        &run_libra_with_stdin_bytes(&["hash-object", "-w", "--stdin"], root, b"stage2\n").stdout,
    )
    .trim()
    .to_string();
    let b3 = String::from_utf8_lossy(
        &run_libra_with_stdin_bytes(&["hash-object", "-w", "--stdin"], root, b"stage3\n").stdout,
    )
    .trim()
    .to_string();

    // Stage conflict entries (stage 1, 2, 3) and a partial conflict (stage 2, 3 only).
    let stage_info = format!(
        "100644 {b1} 1\tconf.txt\n\
         100644 {b2} 2\tconf.txt\n\
         100644 {b3} 3\tconf.txt\n\
         100644 {b2} 2\tpartial.txt\n\
         100644 {b3} 3\tpartial.txt\n"
    );
    assert_cli_success(
        &run_libra_with_stdin_bytes(
            &["update-index", "--index-info"],
            root,
            stage_info.as_bytes(),
        ),
        "populate conflict stages",
    );

    // 1. Explicit unmerged without --stage fails with exit 1; `-a` skips unmerged.
    let unmerged_err = run_libra_command(&["checkout-index", "conf.txt"], root);
    assert_eq!(unmerged_err.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unmerged_err.stderr).contains("is unmerged"));

    fs::remove_file(root.join("tracked.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-a"], root),
        "-a skips unmerged",
    );
    assert!(root.join("tracked.txt").exists());
    assert!(!root.join("conf.txt").exists());

    // 2. `--stage=1`, `--stage=2`, `--stage=3` check out requested stage.
    assert_cli_success(
        &run_libra_command(&["checkout-index", "--stage=2", "conf.txt"], root),
        "--stage=2",
    );
    assert_eq!(
        fs::read_to_string(root.join("conf.txt")).unwrap(),
        "stage2\n"
    );

    let missing_s1 = run_libra_command(&["checkout-index", "--stage=1", "partial.txt"], root);
    assert_eq!(missing_s1.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing_s1.stderr).contains("does not exist at stage 1"));

    // 3. `--stage=all` implies `--temp` and emits `<s1> <s2> <s3>\t<path>`.
    let all_stages = run_libra_command(&["checkout-index", "--stage=all", "partial.txt"], root);
    assert_cli_success(&all_stages, "--stage=all partial.txt");
    let line = String::from_utf8_lossy(&all_stages.stdout);
    let (temps_part, path_part) = line.trim_end().split_once('\t').expect("tab separator");
    assert_eq!(path_part, "partial.txt");
    let cols: Vec<&str> = temps_part.split(' ').collect();
    assert_eq!(cols.len(), 3);
    assert_eq!(cols[0], ".");
    assert!(cols[1].starts_with(".merge_file_"));
    assert!(cols[2].starts_with(".merge_file_"));
    assert_eq!(fs::read_to_string(root.join(cols[1])).unwrap(), "stage2\n");
    assert_eq!(fs::read_to_string(root.join(cols[2])).unwrap(), "stage3\n");

    // 4. `--temp -z` emits NUL-terminated records.
    let temp_z = run_libra_command(&["checkout-index", "--temp", "-z", "tracked.txt"], root);
    assert_cli_success(&temp_z, "--temp -z");
    assert!(temp_z.stdout.ends_with(b"\0"));
    let rec = String::from_utf8_lossy(&temp_z.stdout[..temp_z.stdout.len() - 1]);
    let (tmp_name, rec_path) = rec.split_once('\t').expect("tab in --temp -z");
    assert_eq!(rec_path, "tracked.txt");
    assert_eq!(
        fs::read_to_string(root.join(tmp_name)).unwrap(),
        "tracked\n"
    );
}

#[test]
fn checkout_index_stdin_skip_worktree_stat_update_and_conflicts() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::write(root.join("b.txt"), "b-content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], root), "add b.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add b", "--no-verify"], root),
        "commit b.txt",
    );

    // 1. `--stdin -z` checks out listed paths.
    fs::remove_file(root.join("tracked.txt")).unwrap();
    fs::remove_file(root.join("b.txt")).unwrap();
    let stdin_z = run_libra_with_stdin_bytes(
        &["checkout-index", "-z", "--stdin"],
        root,
        b"tracked.txt\0b.txt\0",
    );
    assert_cli_success(&stdin_z, "checkout-index -z --stdin");
    assert_eq!(
        fs::read_to_string(root.join("b.txt")).unwrap(),
        "b-content\n"
    );

    // 2. Mutual exclusions exit 128.
    assert_eq!(
        run_libra_command(&["checkout-index", "-a", "b.txt"], root)
            .status
            .code(),
        Some(128)
    );
    assert_eq!(
        run_libra_with_stdin_bytes(&["checkout-index", "-a", "--stdin"], root, b"")
            .status
            .code(),
        Some(128)
    );
    assert_eq!(
        run_libra_with_stdin_bytes(&["checkout-index", "--stdin", "b.txt"], root, b"")
            .status
            .code(),
        Some(128)
    );

    // 3. `skip-worktree`: `-a` skips, explicit refuses, `--ignore-skip-worktree-bits` checks out.
    mark_skip_worktree(root, "b.txt");
    fs::remove_file(root.join("b.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-a", "-f"], root),
        "-a skips skip-worktree",
    );
    assert!(!root.join("b.txt").exists());

    let explicit_skip = run_libra_command(&["checkout-index", "b.txt"], root);
    assert_eq!(explicit_skip.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&explicit_skip.stderr).contains("skip-worktree enabled"));

    assert_cli_success(
        &run_libra_command(
            &["checkout-index", "-a", "--ignore-skip-worktree-bits", "-f"],
            root,
        ),
        "--ignore-skip-worktree-bits",
    );
    assert!(root.join("b.txt").exists());

    // 4. `-u` updates index stat cache (diff-files becomes empty after dirty edit + `-u -f`).
    fs::write(root.join("tracked.txt"), "dirty-different-len\n").unwrap();
    let dirty_diff = libra_stdout(&["diff-files", "--raw"], root);
    assert!(dirty_diff.contains("tracked.txt"));
    assert_cli_success(
        &run_libra_command(&["checkout-index", "-u", "-f", "tracked.txt"], root),
        "checkout-index -u -f",
    );
    assert!(
        libra_stdout(&["diff-files", "--raw"], root)
            .trim()
            .is_empty(),
        "diff-files must be clean after -u -f"
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--refresh"], root),
        "update-index --refresh after checkout-index -u -f",
    );
}

#[test]
fn checkout_index_security_refuses_symlink_parents_and_bare_repos() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let outside = tempdir().expect("outside dir");
    fs::write(outside.path().join("secret.txt"), "secret\n").unwrap();

    // Stage `symdir/pwn.txt` in index, then replace `symdir` on disk with a symlink to `outside`.
    let blob_oid = libra_stdout(&["rev-parse", "HEAD:tracked.txt"], root)
        .trim()
        .to_string();
    let spec = format!("100644 {blob_oid}\tsymdir/pwn.txt\n");
    assert_cli_success(
        &run_libra_with_stdin_bytes(&["update-index", "--index-info"], root, spec.as_bytes()),
        "stage symdir/pwn.txt",
    );

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), root.join("symdir")).unwrap();
        let escaped = run_libra_command(&["checkout-index", "-f", "symdir/pwn.txt"], root);
        assert_eq!(
            escaped.status.code(),
            Some(128),
            "symlink parent traversal must fail closed: stderr={}",
            String::from_utf8_lossy(&escaped.stderr)
        );
        assert!(
            !outside.path().join("pwn.txt").exists(),
            "must never write through a symlinked parent directory"
        );

        // Symlinked `--prefix` directory inside worktree must also be refused.
        let sym_pref = run_libra_command(
            &["checkout-index", "-f", "--prefix=symdir/", "tracked.txt"],
            root,
        );
        assert_eq!(sym_pref.status.code(), Some(128));
        assert!(!outside.path().join("tracked.txt").exists());
    }

    // Bare repository refuses checkout-index (even with --prefix or --temp).
    let bare = tempdir().expect("bare repo");
    assert_cli_success(
        &run_libra_command(&["init", "--bare"], bare.path()),
        "init bare",
    );
    let bare_out = run_libra_command(&["checkout-index", "-a"], bare.path());
    assert_eq!(bare_out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&bare_out.stderr).contains("must be run in a work tree"),
        "stderr={}",
        String::from_utf8_lossy(&bare_out.stderr)
    );
}

#[test]
fn checkout_index_sha256_json_and_sqlite_parity() {
    let repo256 = create_committed_repo_with_format("sha256");
    let root256 = repo256.path();
    fs::remove_file(root256.join("tracked.txt")).unwrap();
    let json_out = run_libra_command(&["--json", "checkout-index", "-a"], root256);
    assert_cli_success(&json_out, "checkout-index --json sha256");
    let parsed = parse_json_stdout(&json_out);
    assert_eq!(parsed["data"]["checked_out"][0], "tracked.txt");
    assert_eq!(
        fs::read_to_string(root256.join("tracked.txt")).unwrap(),
        "tracked\n"
    );

    #[cfg(feature = "storage-sqlite")]
    {
        let sqlite_repo = super::create_committed_sqlite_repo_via_cli();
        let sroot = sqlite_repo.path();
        fs::remove_file(sroot.join("tracked.txt")).unwrap();
        assert_cli_success(
            &run_libra_command(&["checkout-index", "-a"], sroot),
            "checkout-index sqlite",
        );
        assert_eq!(
            fs::read_to_string(sroot.join("tracked.txt")).unwrap(),
            "tracked\n"
        );
    }
}

#[test]
fn checkout_index_prefix_refuses_protected_metadata_dirs() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for name in ["HEAD", "description"] {
        fs::write(root.join(name), "pwned\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", name], root),
            "stage metadata-named file",
        );
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add metadata names"], root),
        "commit metadata-named files",
    );

    let desc_guard = root.join(".libra/description");
    fs::write(&desc_guard, "keep\n").unwrap();
    for prefix in [".git/", ".libra/", ".GIT/", ".LIBRA/"] {
        let out = run_libra_command(&["checkout-index", "--prefix", prefix, "-f", "-a"], root);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for --prefix={prefix}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(fs::read_to_string(&desc_guard).unwrap(), "keep\n");
    assert!(!root.join(".libra/HEAD").exists());
    assert!(!root.join(".git/HEAD").exists());

    // Relative escaping `--prefix=../out/` and absolute `--prefix=<dir>/abs-out/nested/` succeed,
    // while symlinked escaping/absolute aliases into `.libra` or `.git` fail closed (exit 128).
    let work_container = tempdir().expect("container");
    let sub_work = work_container.path().join("repo");
    fs::create_dir_all(&sub_work).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &sub_work), "init repo");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], &sub_work),
        "cfg user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], &sub_work),
        "cfg user.email",
    );
    fs::write(sub_work.join("safe.txt"), "safe\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "safe.txt"], &sub_work),
        "add safe",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1"], &sub_work),
        "commit safe",
    );

    assert_cli_success(
        &run_libra_command(&["checkout-index", "--prefix=../out/", "-a"], &sub_work),
        "escaping ../out/ succeeds cleanly",
    );
    assert_eq!(
        fs::read_to_string(work_container.path().join("out/safe.txt")).unwrap(),
        "safe\n"
    );

    let abs_out = work_container.path().join("abs-out/nested/");
    assert_cli_success(
        &run_libra_command(
            &[
                "checkout-index",
                "--prefix",
                abs_out.to_str().unwrap(),
                "-a",
            ],
            &sub_work,
        ),
        "absolute nested --prefix succeeds via beneath",
    );
    assert_eq!(
        fs::read_to_string(work_container.path().join("abs-out/nested/safe.txt")).unwrap(),
        "safe\n"
    );

    #[cfg(unix)]
    {
        let alias = work_container.path().join("alias");
        std::os::unix::fs::symlink(sub_work.join(".libra"), &alias).unwrap();

        let rel_alias = run_libra_command(
            &["checkout-index", "--prefix=../alias/objects/", "-f", "-a"],
            &sub_work,
        );
        assert_eq!(
            rel_alias.status.code(),
            Some(128),
            "escaping relative symlink alias must fail closed: stderr={}",
            String::from_utf8_lossy(&rel_alias.stderr)
        );
        assert!(!sub_work.join(".libra/objects/safe.txt").exists());

        let abs_alias_prefix = format!("{}/objects/", alias.display());
        let abs_alias = run_libra_command(
            &["checkout-index", "--prefix", &abs_alias_prefix, "-f", "-a"],
            &sub_work,
        );
        assert_eq!(
            abs_alias.status.code(),
            Some(128),
            "absolute symlink alias must fail closed: stderr={}",
            String::from_utf8_lossy(&abs_alias.stderr)
        );
        assert!(!sub_work.join(".libra/objects/safe.txt").exists());
    }
}

#[test]
fn checkout_index_temp_stage_all_cleans_up_files_on_submodule_failure() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let blob_oid = libra_stdout(&["rev-parse", "HEAD:tracked.txt"], root)
        .trim()
        .to_string();
    let sub_oid = "1111111111111111111111111111111111111111";
    let entries_before: Vec<_> = fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();

    // Stage 2 is a regular blob and stage 3 is a gitlink submodule: `--temp --stage=all`
    // writes stage 2 first and must unlink it if stage 3 fails as a submodule.
    let spec = format!(
        "100644 {blob_oid} 2\tmix.txt\n\
         160000 {sub_oid} 3\tmix.txt\n"
    );
    assert_cli_success(
        &run_libra_with_stdin_bytes(&["update-index", "--index-info"], root, spec.as_bytes()),
        "stage mixed blob/gitlink conflict",
    );

    let out = run_libra_command(
        &["checkout-index", "--temp", "--stage=all", "mix.txt"],
        root,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "mixed submodule conflict --stage=all must exit 1: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "failed mixed --stage=all must not emit partial temp paths: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let leaked_merge_files: Vec<_> = fs::read_dir(root)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".merge_file_") || name.starts_with(".merge_link_"))
        .collect();
    assert!(
        leaked_merge_files.is_empty(),
        "failed --stage=all leaked temp files: {leaked_merge_files:?} (before={entries_before:?})"
    );
}

#[cfg(unix)]
#[test]
fn checkout_index_force_replaces_regular_file_and_symlink_with_indexed_symlink() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let target_blob = libra_stdout(&["rev-parse", "HEAD:tracked.txt"], root);
    let _ = target_blob;

    let sym_oid_out =
        run_libra_with_stdin_bytes(&["hash-object", "-w", "--stdin"], root, b"target_new.txt");
    assert_cli_success(&sym_oid_out, "hash-object symlink target");
    let sym_oid = String::from_utf8_lossy(&sym_oid_out.stdout)
        .trim()
        .to_string();
    let spec = format!("120000 {sym_oid}\tlink.txt\n");
    assert_cli_success(
        &run_libra_with_stdin_bytes(&["update-index", "--index-info"], root, spec.as_bytes()),
        "stage symlink link.txt",
    );

    // 1. Existing regular file at `link.txt`: without `-f` refuses, with `-f` replaces with indexed symlink.
    fs::write(root.join("link.txt"), "regular file content\n").unwrap();
    let no_force_reg = run_libra_command(&["checkout-index", "link.txt"], root);
    assert!(
        !no_force_reg.status.success(),
        "without -f, checkout-index must refuse overwriting regular file with symlink"
    );
    assert!(
        fs::symlink_metadata(root.join("link.txt"))
            .unwrap()
            .file_type()
            .is_file()
    );

    assert_cli_success(
        &run_libra_command(&["checkout-index", "-f", "link.txt"], root),
        "checkout-index -f replaces regular file with symlink",
    );
    let meta1 = fs::symlink_metadata(root.join("link.txt")).unwrap();
    assert!(meta1.file_type().is_symlink(), "expected symlink on disk");
    assert_eq!(
        fs::read_link(root.join("link.txt")).unwrap(),
        Path::new("target_new.txt")
    );

    // 2. Existing symlink at `link.txt` pointing elsewhere: without `-f` refuses, with `-f` replaces target.
    fs::remove_file(root.join("link.txt")).unwrap();
    std::os::unix::fs::symlink("target_old.txt", root.join("link.txt")).unwrap();
    let no_force_sym = run_libra_command(&["checkout-index", "link.txt"], root);
    assert!(
        !no_force_sym.status.success(),
        "without -f, checkout-index must refuse overwriting existing symlink"
    );
    assert_eq!(
        fs::read_link(root.join("link.txt")).unwrap(),
        Path::new("target_old.txt")
    );

    assert_cli_success(
        &run_libra_command(&["checkout-index", "-f", "link.txt"], root),
        "checkout-index -f replaces existing symlink with indexed symlink",
    );
    let meta2 = fs::symlink_metadata(root.join("link.txt")).unwrap();
    assert!(meta2.file_type().is_symlink(), "expected symlink on disk");
    assert_eq!(
        fs::read_link(root.join("link.txt")).unwrap(),
        Path::new("target_new.txt")
    );
}

#[test]
fn checkout_index_force_replaces_empty_dir_but_refuses_non_empty_dir() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let tracked_contents = fs::read_to_string(root.join("tracked.txt")).expect("read tracked.txt");

    // 1. Replace tracked.txt with an empty directory -> `-f` removes empty dir and materializes file.
    fs::remove_file(root.join("tracked.txt")).expect("remove tracked.txt");
    fs::create_dir(root.join("tracked.txt")).expect("mkdir empty tracked.txt");
    let empty_dir_out = run_libra_command(&["checkout-index", "-f", "tracked.txt"], root);
    assert_cli_success(&empty_dir_out, "checkout-index -f should replace empty dir");
    assert!(
        root.join("tracked.txt").is_file(),
        "tracked.txt must be materialized as regular file"
    );
    assert_eq!(
        fs::read_to_string(root.join("tracked.txt")).expect("re-read tracked.txt"),
        tracked_contents
    );

    // 2. Replace tracked.txt with a non-empty directory containing an untracked file -> `-f` must fail
    //    and preserve the untracked file intact.
    fs::remove_file(root.join("tracked.txt")).expect("remove tracked.txt");
    fs::create_dir(root.join("tracked.txt")).expect("mkdir non-empty tracked.txt");
    let untracked = root.join("tracked.txt/important_untracked.txt");
    fs::write(&untracked, "keep-me\n").expect("write untracked inside dir");

    let non_empty_out = run_libra_command(&["checkout-index", "-f", "tracked.txt"], root);
    assert_eq!(
        non_empty_out.status.code(),
        Some(128),
        "checkout-index -f must refuse replacing non-empty dir: stderr={}",
        String::from_utf8_lossy(&non_empty_out.stderr)
    );
    assert!(
        root.join("tracked.txt").is_dir(),
        "non-empty directory must remain intact"
    );
    assert_eq!(
        fs::read_to_string(&untracked).expect("untracked file must survive"),
        "keep-me\n"
    );
}
