//! Windows NTFS RCE guard coverage across worktree-materializing commands.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

use tempfile::tempdir;

use super::*;

fn success_text(output: Output, context: &str) -> String {
    assert_cli_success(&output, context);
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn assert_no_nested_false_positive(output: &Output, label: &str, command: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("nested.txt"),
        "{command} falsely rejected legitimate sub/nested.txt for {label}: {stderr}"
    );
}

fn assert_nested_file_intact(repo: &Path, context: &str) {
    let nested = repo.join("sub").join("nested.txt");
    let actual = fs::read_to_string(&nested)
        .unwrap_or_else(|error| panic!("failed to read sub/nested.txt after {context}: {error}"));
    assert_eq!(actual, "nested\n", "sub/nested.txt changed after {context}");
}

fn object_id(repo: &Path, content: &str) -> String {
    let output = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], repo, content);
    success_text(output, "hash-object -w --stdin")
}

fn mktree(repo: &Path, records: &[String]) -> String {
    let mut stdin = records.join("\n");
    stdin.push('\n');
    let output = run_libra_command_with_stdin(&["mktree"], repo, &stdin);
    success_text(output, "mktree")
}

fn tree_with_entries(repo: &Path, entries: &[(Vec<&str>, &str)]) -> String {
    fn build(repo: &Path, entries: &[(Vec<&str>, &str)]) -> String {
        let mut names = BTreeSet::new();
        for (components, _) in entries {
            assert!(!components.is_empty(), "tree entry path must not be empty");
            names.insert(components[0]);
        }
        let mut records = Vec::new();
        for name in names {
            if let Some((_, content)) = entries
                .iter()
                .find(|(components, _)| components.len() == 1 && components[0] == name)
            {
                let blob = object_id(repo, content);
                records.push(format!("100644 blob {blob}\t{name}"));
            } else {
                let children: Vec<(Vec<&str>, &str)> = entries
                    .iter()
                    .filter(|(components, _)| components.len() > 1 && components[0] == name)
                    .map(|(components, content)| (components[1..].to_vec(), *content))
                    .collect();
                let subtree = build(repo, &children);
                records.push(format!("040000 tree {subtree}\t{name}"));
            }
        }
        mktree(repo, &records)
    }

    build(repo, entries)
}

fn tree_with_path(repo: &Path, components: &[&str], content: &str) -> String {
    tree_with_entries(repo, &[(components.to_vec(), content)])
}

fn commit_tree(repo: &Path, tree: &str, parent: Option<&str>, message: &str) -> String {
    let mut args = vec!["commit-tree", tree];
    if let Some(parent) = parent {
        args.push("-p");
        args.push(parent);
    }
    args.push("-m");
    args.push(message);
    let output = run_libra_command(&args, repo);
    success_text(output, "commit-tree")
}

fn head_oid(repo: &Path) -> String {
    success_text(
        run_libra_command(&["rev-parse", "HEAD"], repo),
        "rev-parse HEAD",
    )
}

fn point_head_at(repo: &Path, oid: &str) {
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], repo);
    let reference = if symbolic.status.success() {
        let value = String::from_utf8_lossy(&symbolic.stdout).trim().to_string();
        if value.is_empty() {
            "refs/heads/main".to_string()
        } else {
            value
        }
    } else {
        let output = run_libra_command(&["symbolic-ref", "HEAD", "refs/heads/main"], repo);
        success_text(output, "symbolic-ref HEAD refs/heads/main");
        "refs/heads/main".to_string()
    };
    let output = run_libra_command(&["update-ref", &reference, oid], repo);
    success_text(output, "update-ref HEAD branch");
}

fn init_committed_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);
    #[cfg(not(windows))]
    assert_cli_success(
        &run_libra_command(&["config", "core.protectNTFS", "true"], &repo),
        "enable core.protectNTFS for Linux CI",
    );
    fs::write(repo.join("tracked.txt"), "tracked\n").expect("write tracked.txt");
    fs::create_dir_all(repo.join("sub")).expect("create sub directory");
    fs::write(repo.join("sub").join("nested.txt"), "nested\n").expect("write sub/nested.txt");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt", "sub/nested.txt"], &repo),
        "add tracked.txt and sub/nested.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &repo),
        "commit base",
    );
    repo
}

fn unsafe_commit(repo: &Path, parent: &str, components: &[&str]) -> String {
    let tree = tree_with_entries(
        repo,
        &[
            (vec!["tracked.txt"], "tracked\n"),
            (vec!["sub", "nested.txt"], "nested\n"),
            (components.to_vec(), "#!/bin/sh\n"),
        ],
    );
    commit_tree(repo, &tree, Some(parent), "unsafe tree")
}

fn assert_no_hook_artifacts(repo: &Path) {
    assert!(
        !repo
            .join(".libra")
            .join("hooks")
            .join("post-checkout")
            .exists(),
        "unexpected .libra/hooks/post-checkout"
    );
    assert!(
        !repo
            .join("LIBRA~1")
            .join("hooks")
            .join("post-checkout")
            .exists(),
        "unexpected LIBRA~1/hooks/post-checkout"
    );
    assert!(
        !repo
            .join(".git")
            .join("hooks")
            .join("post-checkout")
            .exists(),
        "unexpected .git/hooks/post-checkout"
    );
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let mode = permissions.mode();
        permissions.set_mode(if readonly {
            mode & !0o222
        } else {
            mode | 0o200
        });
    }
    #[cfg(not(unix))]
    {
        permissions.set_readonly(readonly);
    }
    fs::set_permissions(path, permissions).expect("set permissions");
}

fn unsafe_path_cases() -> [(&'static str, Vec<&'static str>); 5] {
    [
        (
            ".libra./hooks/post-checkout",
            vec![".libra.", "hooks", "post-checkout"],
        ),
        (
            "LIBRA~1/hooks/post-checkout",
            vec!["LIBRA~1", "hooks", "post-checkout"],
        ),
        (
            ".git/hooks/post-checkout",
            vec![".git", "hooks", "post-checkout"],
        ),
        (r"..\escape.txt", vec![r"..\escape.txt"]),
        ("CON", vec!["CON"]),
    ]
}

#[test]
fn clone_and_sparse_clone_reject_unsafe_tree_entries_atomically() {
    for (label, components) in unsafe_path_cases() {
        let root = tempdir().expect("tempdir");
        let source = root.path().join("source");
        init_repo_via_cli(&source);
        configure_identity_via_cli(&source);
        let tree = tree_with_entries(
            &source,
            &[
                (vec!["tracked.txt"], "tracked\n"),
                (vec!["sub", "nested.txt"], "nested\n"),
                (components.clone(), "#!/bin/sh\n"),
            ],
        );
        let commit = commit_tree(&source, &tree, None, "unsafe root");
        point_head_at(&source, &commit);

        let dest = root.path().join("clone");
        let mut clone_args = Vec::new();
        #[cfg(not(windows))]
        clone_args.extend(["-c", "core.protectNTFS=true"]);
        clone_args.extend([
            "clone",
            source.to_str().expect("source UTF-8"),
            dest.to_str().expect("dest UTF-8"),
        ]);
        let output = run_libra_command(&clone_args, root.path());
        assert!(
            !output.status.success(),
            "clone must reject {label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_no_nested_false_positive(&output, label, "clone");
        assert!(
            !dest.join("tracked.txt").exists(),
            "clone must fail before materializing any file for {label}"
        );
        assert!(
            !dest.join("sub").join("nested.txt").exists(),
            "clone must not materialize sub/nested.txt for {label}"
        );
        assert_no_hook_artifacts(&dest);
        assert!(
            !root.path().join("escape.txt").exists(),
            "clone escaped outside the worktree for {label}"
        );

        let sparse_dest = root.path().join("sparse-clone");
        let mut sparse_args = Vec::new();
        #[cfg(not(windows))]
        sparse_args.extend(["-c", "core.protectNTFS=true"]);
        sparse_args.extend([
            "clone",
            "--sparse",
            source.to_str().expect("source UTF-8"),
            sparse_dest.to_str().expect("sparse dest UTF-8"),
        ]);
        let sparse = run_libra_command(&sparse_args, root.path());
        assert!(
            !sparse.status.success(),
            "clone --sparse must reject {label}: {}",
            String::from_utf8_lossy(&sparse.stderr)
        );
        assert_no_nested_false_positive(&sparse, label, "clone --sparse");
        assert!(
            !sparse_dest.join("tracked.txt").exists(),
            "clone --sparse must fail before materializing cone entries for {label}"
        );
        assert!(
            !sparse_dest.join("sub").join("nested.txt").exists(),
            "clone --sparse must not materialize sub/nested.txt for {label}"
        );
        assert_no_hook_artifacts(&sparse_dest);
        assert!(
            !root.path().join("escape.txt").exists(),
            "clone --sparse escaped outside the worktree for {label}"
        );
    }
}

#[test]
fn restore_and_reset_hard_reject_unsafe_tree_entries_atomically() {
    for (label, components) in unsafe_path_cases() {
        let root = tempdir().expect("tempdir");
        let repo = init_committed_repo(root.path());
        let base = head_oid(&repo);
        let target = unsafe_commit(&repo, &base, &components);
        let index_before = fs::read(repo.join(".libra/index")).expect("read index before");

        let restore = run_libra_command(
            &[
                "restore",
                "--source",
                &target,
                "--staged",
                "--worktree",
                ".",
            ],
            &repo,
        );
        assert!(
            !restore.status.success(),
            "restore must reject {label}: {}",
            String::from_utf8_lossy(&restore.stderr)
        );
        assert_no_nested_false_positive(&restore, label, "restore");
        assert_eq!(
            fs::read(repo.join(".libra/index")).expect("read index after restore"),
            index_before,
            "restore must leave the index unchanged for {label}"
        );
        assert_eq!(
            fs::read_to_string(repo.join("tracked.txt")).expect("read tracked.txt"),
            "tracked\n",
            "restore must leave worktree files unchanged for {label}"
        );
        assert_nested_file_intact(&repo, "restore rejection");
        assert_no_hook_artifacts(&repo);
        assert!(!root.path().join("escape.txt").exists());

        let reset = run_libra_command(&["reset", "--hard", &target], &repo);
        assert!(
            !reset.status.success(),
            "reset --hard must reject {label}: {}",
            String::from_utf8_lossy(&reset.stderr)
        );
        assert_no_nested_false_positive(&reset, label, "reset --hard");
        assert_eq!(
            head_oid(&repo),
            base,
            "reset --hard must not move HEAD for {label}"
        );
        assert_eq!(
            fs::read(repo.join(".libra/index")).expect("read index after reset"),
            index_before,
            "reset --hard must leave the index unchanged for {label}"
        );
        assert_nested_file_intact(&repo, "reset --hard rejection");
        assert_no_hook_artifacts(&repo);
        assert!(!root.path().join("escape.txt").exists());
    }
}

#[test]
fn restore_and_reset_hard_accept_legitimate_nested_paths() {
    let root = tempdir().expect("tempdir");
    let repo = init_committed_repo(root.path());
    let nested = repo.join("sub").join("nested.txt");

    fs::write(&nested, "modified\n").expect("modify sub/nested.txt");
    let restore = run_libra_command(&["restore", "--", "sub/nested.txt"], &repo);
    assert_cli_success(&restore, "restore sub/nested.txt");
    assert_eq!(
        fs::read_to_string(&nested).expect("read restored sub/nested.txt"),
        "nested\n"
    );

    fs::write(&nested, "modified again\n").expect("modify sub/nested.txt again");
    let reset = run_libra_command(&["reset", "--hard", "HEAD"], &repo);
    assert_cli_success(&reset, "reset --hard HEAD with sub/nested.txt");
    assert_eq!(
        fs::read_to_string(&nested).expect("read reset sub/nested.txt"),
        "nested\n"
    );
}

#[test]
fn apply_checkout_index_and_sparse_checkout_reject_ntfs_aliases() {
    for (label, components) in [
        (
            ".libra./hooks/post-checkout",
            vec![".libra.", "hooks", "post-checkout"],
        ),
        (
            "LIBRA~1/hooks/post-checkout",
            vec!["LIBRA~1", "hooks", "post-checkout"],
        ),
        ("LIBRAI~1", vec!["LIBRAI~1"]),
    ] {
        let root = tempdir().expect("tempdir");
        let repo = init_committed_repo(root.path());
        let target = components.join("/");

        // apply: safe sections (including the nested path) precede the unsafe
        // target, yet preflight must reject before writing any of them.
        let patch_path = root.path().join("unsafe.patch");
        let patch = format!(
            "diff --git a/safe.txt b/safe.txt\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/safe.txt\n\
             @@ -0,0 +1 @@\n\
             +safe\n\
             diff --git a/sub/nested.txt b/sub/nested.txt\n\
             --- a/sub/nested.txt\n\
             +++ b/sub/nested.txt\n\
             @@ -1 +1 @@\n\
             -nested\n\
             +safe-nested\n\
             diff --git a/{target} b/{target}\n\
             new file mode 100644\n\
             --- /dev/null\n\
             +++ b/{target}\n\
             @@ -0,0 +1 @@\n\
             +pwn\n"
        );
        fs::write(&patch_path, patch).expect("write patch");
        let applied =
            run_libra_command(&["apply", patch_path.to_str().expect("patch UTF-8")], &repo);
        assert!(
            !applied.status.success(),
            "apply must reject {label}: {}",
            String::from_utf8_lossy(&applied.stderr)
        );
        assert_no_nested_false_positive(&applied, label, "apply");
        assert!(
            !repo.join("safe.txt").exists(),
            "apply wrote an earlier file before rejecting {label}"
        );
        assert_nested_file_intact(&repo, "apply rejection");
        assert_no_hook_artifacts(&repo);

        // checkout-index and sparse-checkout operate from an index containing
        // the unsafe entry; remove both safe entries so an early write is visible.
        let blob = object_id(&repo, "pwn\n");
        let spec = format!("100644,{blob},{target}");
        assert_cli_success(
            &run_libra_command(&["update-index", "--cacheinfo", &spec], &repo),
            "update-index unsafe path",
        );
        fs::remove_file(repo.join("tracked.txt")).expect("remove tracked.txt");
        fs::remove_file(repo.join("sub").join("nested.txt")).expect("remove sub/nested.txt");

        let checkout = run_libra_command(&["checkout-index", "-a"], &repo);
        assert!(
            !checkout.status.success(),
            "checkout-index must reject {label}: {}",
            String::from_utf8_lossy(&checkout.stderr)
        );
        assert_no_nested_false_positive(&checkout, label, "checkout-index");
        assert!(
            !repo.join("tracked.txt").exists(),
            "checkout-index wrote an earlier entry before rejecting {label}"
        );
        assert!(
            !repo.join("sub").join("nested.txt").exists(),
            "checkout-index wrote sub/nested.txt before rejecting {label}"
        );
        assert_no_hook_artifacts(&repo);

        let sparse = run_libra_command(&["sparse-checkout", "init", "--cone"], &repo);
        assert!(
            !sparse.status.success(),
            "sparse-checkout must reject {label}: {}",
            String::from_utf8_lossy(&sparse.stderr)
        );
        assert_no_nested_false_positive(&sparse, label, "sparse-checkout");
        assert!(
            !repo.join("tracked.txt").exists(),
            "sparse-checkout materialized an entry before rejecting {label}"
        );
        assert!(
            !repo.join("sub").join("nested.txt").exists(),
            "sparse-checkout materialized sub/nested.txt before rejecting {label}"
        );
        assert_no_hook_artifacts(&repo);
    }
}

#[test]
fn cherry_pick_rebase_revert_and_hydrate_reject_unsafe_tree_entries() {
    for (label, components) in unsafe_path_cases() {
        let root = tempdir().expect("tempdir");
        let repo = init_committed_repo(root.path());
        let base = head_oid(&repo);
        let unsafe_oid = unsafe_commit(&repo, &base, &components);
        let index_before = fs::read(repo.join(".libra/index")).expect("read index before");

        let cherry = run_libra_command(&["cherry-pick", &unsafe_oid], &repo);
        assert!(
            !cherry.status.success(),
            "cherry-pick must reject {label}: {}",
            String::from_utf8_lossy(&cherry.stderr)
        );
        assert_no_nested_false_positive(&cherry, label, "cherry-pick");
        assert_eq!(head_oid(&repo), base, "cherry-pick moved HEAD for {label}");
        assert_eq!(
            fs::read(repo.join(".libra/index")).expect("index after cherry-pick"),
            index_before
        );
        assert_nested_file_intact(&repo, "cherry-pick rejection");
        assert_no_hook_artifacts(&repo);

        let revert = run_libra_command(&["revert", "--no-edit", &unsafe_oid], &repo);
        assert!(
            !revert.status.success(),
            "revert must reject {label}: {}",
            String::from_utf8_lossy(&revert.stderr)
        );
        assert_no_nested_false_positive(&revert, label, "revert");
        assert_eq!(head_oid(&repo), base, "revert moved HEAD for {label}");
        assert_nested_file_intact(&repo, "revert rejection");
        assert_no_hook_artifacts(&repo);

        // Rebase main (a normal commit) onto a branch whose tip tree is unsafe.
        fs::write(repo.join("other.txt"), "other\n").expect("write other.txt");
        assert_cli_success(
            &run_libra_command(&["add", "other.txt"], &repo),
            "add other.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main tip", "--no-verify"], &repo),
            "commit main tip",
        );
        let main_tip = head_oid(&repo);
        assert_cli_success(
            &run_libra_command(
                &["update-ref", "refs/heads/unsafe-feature", &unsafe_oid],
                &repo,
            ),
            "update-ref unsafe-feature",
        );
        let rebase = run_libra_command(&["rebase", "unsafe-feature"], &repo);
        assert!(
            !rebase.status.success(),
            "rebase must reject {label}: {}",
            String::from_utf8_lossy(&rebase.stderr)
        );
        assert_no_nested_false_positive(&rebase, label, "rebase");
        assert_eq!(head_oid(&repo), main_tip, "rebase moved HEAD for {label}");
        assert_nested_file_intact(&repo, "rebase rejection");
        assert_no_hook_artifacts(&repo);

        let hydrate = run_libra_command(
            &["hydrate", "--revision", &unsafe_oid, "tracked.txt"],
            &repo,
        );
        assert!(
            !hydrate.status.success(),
            "hydrate must reject {label}: {}",
            String::from_utf8_lossy(&hydrate.stderr)
        );
        assert_no_nested_false_positive(&hydrate, label, "hydrate");
        assert_nested_file_intact(&repo, "hydrate rejection");
        assert_no_hook_artifacts(&repo);
    }
}

#[test]
fn fsck_flags_ntfs_dotmeta_aliases_and_backslashes() {
    let root = tempdir().expect("tempdir");
    let repo = init_committed_repo(root.path());
    for (name, expected) in [
        (".libra", "has .libra"),
        (".LIBRA", "has .libra"),
        (".libra.", "has .libra"),
        ("LIBRA~1", "has .libra"),
        (".git", "has .libra"),
        ("GIT~1", "has .libra"),
        ("LIBRAI~1", "has .libra"),
        (r"dir\file.txt", "full pathname"),
    ] {
        let tree = tree_with_path(&repo, &[name], "x\n");
        let output = run_libra_command(&["fsck", &tree], &repo);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "fsck must reject {name:?}: {stderr}"
        );
        assert!(
            stderr.contains(expected),
            "fsck output for {name:?} should contain {expected:?}: {stderr}"
        );
    }
}

#[test]
fn restore_patch_mode_overwrites_readonly_file() {
    let root = tempdir().expect("tempdir");
    let repo = init_committed_repo(root.path());
    let path = repo.join("tracked.txt");
    fs::write(&path, "modified\n").expect("modify tracked.txt");
    set_readonly(&path, true);

    let output =
        run_libra_command_with_stdin(&["restore", "-p", "--", "tracked.txt"], &repo, "y\n");
    set_readonly(&path, false);
    assert_cli_success(&output, "restore -p over readonly file");
    assert_eq!(
        fs::read_to_string(&path).expect("read restored file"),
        "tracked\n"
    );
}

#[test]
fn restore_rolls_back_earlier_writes_on_mid_write_failure() {
    let root = tempdir().expect("tempdir");
    let repo = init_committed_repo(root.path());
    fs::write(repo.join("a.txt"), "base-a\n").expect("write a base");
    fs::write(repo.join("b.txt"), "base-b\n").expect("write b base");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], &repo),
        "add a and b",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "files", "--no-verify"], &repo),
        "commit files",
    );
    fs::write(repo.join("a.txt"), "changed-a\n").expect("modify a");
    fs::write(repo.join("b.txt"), "changed-b\n").expect("modify b");

    #[cfg(windows)]
    let locked_b = {
        use std::os::windows::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0x1 | 0x2)
            .open(repo.join("b.txt"))
            .expect("lock b.txt without sharing")
    };

    #[cfg(not(windows))]
    let restore = run_libra_command_with_env(
        &["restore", "."],
        &repo,
        &[("LIBRA_TEST_RESTORE_FAIL_PATH", "b.txt")],
    );
    #[cfg(windows)]
    let restore = run_libra_command(&["restore", "."], &repo);
    #[cfg(windows)]
    drop(locked_b);

    assert!(
        !restore.status.success(),
        "restore must fail when b.txt cannot be replaced: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.join("a.txt")).expect("read a after failure"),
        "changed-a\n",
        "earlier worktree write was not rolled back"
    );
    assert_eq!(
        fs::read_to_string(repo.join("b.txt")).expect("read b after failure"),
        "changed-b\n",
        "failed target must retain its pre-restore content"
    );
}
