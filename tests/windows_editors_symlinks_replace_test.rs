//! Windows editor, `core.symlinks=false`, junction-status, and replace-ref
//! integration coverage for Batch 5 / PR-5B.
//!
//! **Layer:** L1 - deterministic, no external services.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tempfile::tempdir;

fn libra_command(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> Command {
    let home = cwd
        .parent()
        .map(|parent| parent.join(".libra-pr5b-home"))
        .unwrap_or_else(|| cwd.join(".libra-pr5b-home"));
    let config_home = home.join(".config");
    let _ = fs::create_dir_all(&config_home);
    let _ = fs::create_dir_all(home.join(".libra"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system.db"),
        )
        .env("LIBRA_TEST", "1")
        .env("LIBRA_NO_AUTO_MAINTENANCE", "1")
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("GIT_EDITOR")
        .env_remove("VISUAL")
        .env_remove("EDITOR")
        .env_remove("GIT_SEQUENCE_EDITOR");
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

fn run_libra(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> Output {
    libra_command(args, cwd, env)
        .stdin(Stdio::null())
        .output()
        .expect("spawn libra")
}

fn run_libra_with_stdin(args: &[&str], cwd: &Path, stdin: &[u8]) -> Output {
    let mut child = libra_command(args, cwd, &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra with stdin");
    child
        .stdin
        .take()
        .expect("take libra stdin")
        .write_all(stdin)
        .expect("write libra stdin");
    child.wait_with_output().expect("wait for libra")
}

fn assert_success(output: &Output, context: &str) -> String {
    assert!(
        output.status.success(),
        "{context} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).expect("create repository directory");
    assert_success(
        &run_libra(&["init", "--vault", "false"], repo, &[]),
        "libra init --vault false",
    );
    assert_success(
        &run_libra(&["config", "user.name", "Test User"], repo, &[]),
        "configure user.name",
    );
    assert_success(
        &run_libra(&["config", "user.email", "test@example.com"], repo, &[]),
        "configure user.email",
    );
}

fn commit_file(repo: &Path, name: &str, bytes: &[u8], message: &str) {
    fs::write(repo.join(name), bytes).expect("write fixture file");
    assert_success(&run_libra(&["add", name], repo, &[]), "stage file");
    assert_success(
        &run_libra(&["commit", "-s", "--no-gpg-sign", "-m", message], repo, &[]),
        "commit fixture",
    );
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).expect("write editor script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = fs::metadata(path).expect("script metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("make editor script executable");
    }
}

fn editor_env_value(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        // Deliberately unquoted: the shared Windows launcher must quote a
        // direct executable/script path containing spaces and apostrophes.
        raw.into_owned()
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}

fn write_overwrite_editor(dir: &Path, stem: &str, message: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join(format!("{stem}.cmd"));
        write_script(&path, &format!("@echo off\r\n>\"%~1\" echo {message}\r\n"));
        path
    }
    #[cfg(not(windows))]
    {
        let path = dir.join(format!("{stem}.sh"));
        write_script(
            &path,
            &format!("#!/bin/sh\nprintf '%s\\n' '{message}' > \"$1\"\n"),
        );
        path
    }
}

fn write_config_append_editor(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let path = dir.join("config editor.cmd");
        write_script(
            &path,
            "@echo off\r\n>>\"%~1\" echo [editprobe]\r\n>>\"%~1\" echo value=from-cmd-editor\r\n",
        );
        path
    }
    #[cfg(not(windows))]
    {
        let path = dir.join("config editor.sh");
        write_script(
            &path,
            "#!/bin/sh\nprintf '\\n[editprobe]\\nvalue=from-cmd-editor\\n' >> \"$1\"\n",
        );
        path
    }
}

#[test]
fn editor_commands_with_spaces_work_for_config_commit_and_tag() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("repo with spaces and 'quote'");
    init_repo(&repo);
    let editor_dir = temp.path().join("editor's tools with spaces");
    fs::create_dir_all(&editor_dir).expect("create editor directory");

    // `libra config --edit`
    let config_editor = write_config_append_editor(&editor_dir);
    let config_editor_env = editor_env_value(&config_editor);
    let config_edit = run_libra(
        &["config", "--edit"],
        &repo,
        &[("GIT_EDITOR", &config_editor_env)],
    );
    assert_success(&config_edit, "libra config --edit");
    let edited_value = assert_success(
        &run_libra(&["config", "--get", "editprobe.value"], &repo, &[]),
        "read value written by config editor",
    );
    assert_eq!(edited_value, "from-cmd-editor");

    // `libra commit` without `-m`
    fs::write(repo.join("commit.txt"), "commit content\n").expect("write commit file");
    assert_success(
        &run_libra(&["add", "commit.txt"], &repo, &[]),
        "stage commit file",
    );
    let commit_editor = write_overwrite_editor(&editor_dir, "commit editor", "commit from editor");
    let commit_editor_env = editor_env_value(&commit_editor);
    let commit = run_libra(
        &["commit", "--no-gpg-sign"],
        &repo,
        &[("GIT_EDITOR", &commit_editor_env)],
    );
    assert_success(&commit, "libra commit with configured editor");
    let log = assert_success(
        &run_libra(&["log", "-1"], &repo, &[]),
        "inspect edited commit",
    );
    assert!(log.contains("commit from editor"), "{log}");

    // `libra tag -a` without `-m`
    let tag_editor = write_overwrite_editor(&editor_dir, "tag editor", "tag from editor");
    let tag_editor_env = editor_env_value(&tag_editor);
    let tag = run_libra(
        &["tag", "-a", "v1"],
        &repo,
        &[("GIT_EDITOR", &tag_editor_env)],
    );
    assert_success(&tag, "libra tag -a with configured editor");
    let tag_object = assert_success(
        &run_libra(&["cat-file", "-p", "v1"], &repo, &[]),
        "inspect edited tag",
    );
    assert!(tag_object.contains("tag from editor"), "{tag_object}");
}

#[cfg(windows)]
#[test]
fn powershell_editor_works_for_commit_without_single_quote_corruption() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("repo with spaces");
    init_repo(&repo);
    fs::write(repo.join("commit.txt"), "powershell content\n").expect("write commit file");
    assert_success(
        &run_libra(&["add", "commit.txt"], &repo, &[]),
        "stage PowerShell commit file",
    );

    let editor_dir = temp.path().join("powershell editor dir");
    fs::create_dir_all(&editor_dir).expect("create PowerShell editor dir");
    let script = editor_dir.join("edit commit.ps1");
    fs::write(
        &script,
        "param([string]$Path)\r\n[IO.File]::WriteAllText($Path, \"commit from powershell\" + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))\r\n",
    )
    .expect("write PowerShell editor");
    let editor = format!(
        "powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"{}\"",
        script.display()
    );
    let commit = run_libra(
        &["commit", "--no-gpg-sign"],
        &repo,
        &[("GIT_EDITOR", &editor)],
    );
    assert_success(&commit, "libra commit with PowerShell editor");
    let log = assert_success(
        &run_libra(&["log", "-1"], &repo, &[]),
        "inspect PowerShell-edited commit",
    );
    assert!(log.contains("commit from powershell"), "{log}");
}

fn create_symlink_entry_commit(repo: &Path) -> String {
    let main_oid = assert_success(
        &run_libra(&["hash-object", "-w", "main.txt"], repo, &[]),
        "hash main.txt",
    );
    let link_oid = assert_success(
        &run_libra_with_stdin(&["hash-object", "-w", "--stdin"], repo, b"main.txt"),
        "hash symlink target bytes",
    );
    let tree_input =
        format!("100644 blob {main_oid}\tmain.txt\n120000 blob {link_oid}\tlink.txt\n");
    let tree_oid = assert_success(
        &run_libra_with_stdin(&["mktree"], repo, tree_input.as_bytes()),
        "mktree with 120000 symlink entry",
    );
    let commit_oid = assert_success(
        &run_libra(
            &["commit-tree", &tree_oid, "-m", "symlink fixture"],
            repo,
            &[],
        ),
        "commit-tree with symlink entry",
    );
    assert_success(
        &run_libra(
            &["update-ref", "refs/heads/link-branch", &commit_oid],
            repo,
            &[],
        ),
        "create branch with symlink entry",
    );
    commit_oid
}

fn assert_clean_status(repo: &Path, context: &str) {
    let status = run_libra(&["status", "--short"], repo, &[]);
    let text = assert_success(&status, context);
    assert!(text.is_empty(), "{context} left status output: {text:?}");
}

#[cfg(windows)]
fn create_dangling_junction(link: &Path, target: &Path) {
    fs::create_dir_all(target).expect("create junction target");
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()
        .expect("run mklink /J");
    assert!(status.success(), "mklink /J failed: {status}");
    fs::remove_dir(target).expect("remove junction target to make it dangling");
    assert!(
        fs::symlink_metadata(link).is_ok(),
        "dangling junction entry must still exist"
    );
    assert!(
        !link.exists(),
        "fixture junction must not resolve to an existing target"
    );
}

#[test]
fn core_symlinks_false_materializes_links_as_regular_files_for_checkout_restore_and_reset() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("symlink repo");
    init_repo(&repo);
    commit_file(&repo, "main.txt", b"base\n", "base commit");
    assert_success(
        &run_libra(&["config", "core.symlinks", "false"], &repo, &[]),
        "disable core.symlinks",
    );
    create_symlink_entry_commit(&repo);

    let checkout = run_libra(&["checkout", "link-branch"], &repo, &[]);
    assert_success(&checkout, "libra checkout with core.symlinks=false");
    let link_path = repo.join("link.txt");
    let metadata = fs::symlink_metadata(&link_path).expect("link.txt should exist");
    assert!(metadata.is_file(), "link.txt must be a regular file");
    assert!(
        !metadata.file_type().is_symlink(),
        "core.symlinks=false must not create a symlink"
    );
    assert_eq!(fs::read(&link_path).expect("read link.txt"), b"main.txt");
    assert_clean_status(&repo, "checkout with core.symlinks=false");

    fs::write(&link_path, b"broken\n").expect("overwrite materialized link file");
    let restore = run_libra(&["restore", "--", "link.txt"], &repo, &[]);
    assert_success(&restore, "libra restore with core.symlinks=false");
    assert_eq!(
        fs::read(&link_path).expect("read restored link.txt"),
        b"main.txt"
    );
    assert!(
        !fs::symlink_metadata(&link_path)
            .expect("restored metadata")
            .file_type()
            .is_symlink(),
        "restore must keep the regular-file representation"
    );
    assert_clean_status(&repo, "restore with core.symlinks=false");

    fs::write(&link_path, b"dirty\n").expect("dirty materialized link file");
    let reset = run_libra(&["reset", "--hard", "HEAD"], &repo, &[]);
    assert_success(&reset, "libra reset --hard with core.symlinks=false");
    assert_eq!(
        fs::read(&link_path).expect("read reset link.txt"),
        b"main.txt"
    );
    assert!(
        !fs::symlink_metadata(&link_path)
            .expect("reset metadata")
            .file_type()
            .is_symlink(),
        "reset must keep the regular-file representation"
    );
    assert_clean_status(&repo, "reset with core.symlinks=false");
}

#[cfg(windows)]
#[test]
fn untracked_ntfs_junction_is_not_reported_as_modified_tracked_file() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("junction repo");
    let external = temp.path().join("external target");
    init_repo(&repo);
    fs::create_dir_all(&external).expect("create external directory");
    fs::write(external.join("secret.txt"), "external\n").expect("write external file");
    commit_file(&repo, "main.txt", b"tracked\n", "base commit");

    let junction = repo.join("junc_dir");
    let status = Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(&junction)
        .arg(&external)
        .status()
        .expect("run mklink /J");
    assert!(status.success(), "mklink /J failed: {status}");

    let output = run_libra(&["status", "--short"], &repo, &[]);
    let text = assert_success(&output, "status with untracked junction");
    assert!(
        !text
            .lines()
            .any(|line| line.starts_with(" M") && line.trim_end().ends_with("junc_dir")),
        "untracked junction must not be reported as a modified tracked file: {text:?}"
    );
    assert!(
        text.lines()
            .any(|line| line.starts_with("??") && line.contains("junc_dir")),
        "untracked junction should be reported as untracked: {text:?}"
    );

    fs::remove_dir(&junction).expect("remove junction fixture");
}

#[cfg(windows)]
#[test]
fn revert_removes_dangling_directory_junction() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("revert junction repo");
    init_repo(&repo);
    commit_file(&repo, "keep.txt", b"base\n", "base commit");
    commit_file(&repo, "junction", b"tracked file\n", "add junction path");

    let junction = repo.join("junction");
    fs::remove_file(&junction).expect("replace tracked file with junction");
    create_dangling_junction(&junction, &temp.path().join("revert-missing-target"));

    let reverted = run_libra(&["revert", "--no-edit", "HEAD"], &repo, &[]);
    assert_success(&reverted, "revert over dangling junction");
    assert!(
        fs::symlink_metadata(&junction).is_err(),
        "revert must remove the dangling junction entry"
    );
    assert_eq!(fs::read_to_string(repo.join("keep.txt")).unwrap(), "base\n");
    assert_clean_status(&repo, "revert over dangling junction");
}

#[cfg(windows)]
#[test]
fn stash_apply_removes_dangling_directory_junction() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("stash junction repo");
    init_repo(&repo);
    commit_file(&repo, "keep.txt", b"base\n", "base commit");

    let junction = repo.join("junction");
    let target = temp.path().join("stash-missing-target");
    create_dangling_junction(&junction, &target);
    let link_target = fs::read_link(&junction).expect("read junction target");
    let link_target_bytes = link_target.to_string_lossy();
    let link_oid = assert_success(
        &run_libra_with_stdin(
            &["hash-object", "-w", "--stdin"],
            &repo,
            link_target_bytes.as_bytes(),
        ),
        "hash junction target bytes",
    );
    let cacheinfo = format!("120000,{link_oid},junction");
    assert_success(
        &run_libra(
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
            &repo,
            &[],
        ),
        "stage tracked junction path",
    );
    assert_success(
        &run_libra(
            &["commit", "-s", "--no-gpg-sign", "-m", "add junction path"],
            &repo,
            &[],
        ),
        "commit tracked junction path",
    );
    assert_success(
        &run_libra(&["update-index", "--force-remove", "junction"], &repo, &[]),
        "stage junction-path deletion",
    );
    assert_success(&run_libra(&["stash", "push"], &repo, &[]), "stash deletion");

    // Stash push restores HEAD as a regular file for core.symlinks=false.
    // Replace it with the dangling reparse entry so Path::exists() is false.
    if fs::symlink_metadata(&junction).is_ok() {
        fs::remove_file(&junction).expect("remove restored link representation");
    }
    create_dangling_junction(&junction, &target);

    let applied = run_libra(&["stash", "apply", "--index"], &repo, &[]);
    assert_success(&applied, "apply stash deletion over dangling junction");
    assert!(
        fs::symlink_metadata(&junction).is_err(),
        "stash apply must remove the dangling junction entry"
    );
    let status = assert_success(
        &run_libra(&["status", "--short"], &repo, &[]),
        "stash apply over dangling junction status",
    );
    assert_eq!(
        status, "D  junction",
        "the stashed junction deletion must be restored in the index"
    );
}

#[test]
fn replace_and_update_ref_replace_namespace_work_and_list_delete() {
    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("replace repo");
    init_repo(&repo);
    commit_file(&repo, "a.txt", b"one\n", "commit one");
    let first = assert_success(&run_libra(&["rev-parse", "HEAD"], &repo, &[]), "first OID");
    commit_file(&repo, "a.txt", b"two\n", "commit two");
    let second = assert_success(&run_libra(&["rev-parse", "HEAD"], &repo, &[]), "second OID");

    let replace = run_libra(&["replace", &first, &second], &repo, &[]);
    assert_success(&replace, "libra replace");
    let loose = repo
        .join(".libra")
        .join("refs")
        .join("replace")
        .join(&first);
    assert_eq!(
        fs::read_to_string(&loose)
            .expect("read loose replace ref")
            .trim(),
        second
    );
    let listed = assert_success(
        &run_libra(&["replace", "-l", "--format", "medium"], &repo, &[]),
        "libra replace -l",
    );
    assert!(listed.contains(&format!("{first} -> {second}")), "{listed}");
    assert_success(
        &run_libra(&["replace", "-d", &first], &repo, &[]),
        "libra replace -d",
    );
    let listed_after_delete = assert_success(
        &run_libra(&["replace", "-l"], &repo, &[]),
        "libra replace -l after delete",
    );
    assert!(
        !listed_after_delete.contains(&first),
        "{listed_after_delete}"
    );

    let update = run_libra(
        &["update-ref", &format!("refs/replace/{first}"), &second],
        &repo,
        &[],
    );
    assert_success(&update, "libra update-ref refs/replace/...");
    assert_eq!(
        fs::read_to_string(&loose)
            .expect("read update-ref loose replace ref")
            .trim(),
        second
    );
    let listed_after_update = assert_success(
        &run_libra(&["replace", "-l"], &repo, &[]),
        "libra replace -l after update-ref",
    );
    assert!(
        listed_after_update.contains(&first),
        "{listed_after_update}"
    );
    assert_success(
        &run_libra(&["replace", "-d", &first], &repo, &[]),
        "libra replace -d after update-ref",
    );
}
