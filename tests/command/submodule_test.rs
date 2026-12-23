//! Integration tests for `libra submodule`, `.gitmodules`, shallow submodules,
//! and `clone --recurse-submodules` (GAW-04 / #552).

use std::{fs, path::Path, str::FromStr};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::index::{Index, IndexEntry},
};
#[cfg(unix)]
use libra::internal::gitmodules::SubmoduleEntry;
use libra::{
    command::submodule::{self, SubmoduleArgs},
    internal::gitmodules::Gitmodules,
    utils::{error::StableErrorCode, output::OutputConfig, test::ChangeDirGuard},
};
use serial_test::serial;
use tempfile::tempdir;

use super::{assert_cli_success, run_libra_command};

fn configure_user(repo: &Path) {
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Submodule Tester"], repo),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "sub@example.com"], repo),
        "config user.email",
    );
}

fn create_two_commit_libra_repo(dir: &Path) -> (String, String) {
    fs::create_dir_all(dir).expect("mkdir repo");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], dir),
        "init repo",
    );
    configure_user(dir);

    fs::write(dir.join("sub.txt"), "commit-1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "sub.txt"], dir), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub c1", "--no-verify"], dir),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], dir).stdout)
        .trim()
        .to_string();

    fs::write(dir.join("sub.txt"), "commit-2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "sub.txt"], dir), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub c2", "--no-verify"], dir),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], dir).stdout)
        .trim()
        .to_string();
    (c1, c2)
}

async fn run_submodule_in(repo: &Path, argv: &[&str]) -> libra::utils::error::CliResult<()> {
    let _guard = ChangeDirGuard::new(repo);
    let mut full = Vec::with_capacity(argv.len() + 1);
    full.push("submodule");
    full.extend_from_slice(argv);
    let parsed = SubmoduleArgs::try_parse_from(full).expect("parse submodule args");
    submodule::execute_safe(parsed, &OutputConfig::default()).await
}

#[tokio::test]
#[serial(cwd)]
async fn gaw04_lib_submodule_add_status_and_gitlink_staging() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    let (_c1, c2) = create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    fs::write(super_dir.join("README.md"), "superproject\n").expect("write readme");
    assert_cli_success(
        &run_libra_command(&["add", "README.md"], &super_dir),
        "add readme",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "initial super", "--no-verify"],
            &super_dir,
        ),
        "commit super",
    );

    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "libs/sub"])
        .await
        .expect("submodule add should succeed");

    // Verify `.gitmodules` was written and roundtrips cleanly.
    let gm = Gitmodules::load_from_worktree(&super_dir).expect("load .gitmodules");
    let entry = gm
        .find_by_path("libs/sub")
        .expect("libs/sub entry in .gitmodules");
    assert_eq!(entry.name, "libs/sub");
    assert_eq!(entry.url, sub_url);

    // Verify parent index contains BOTH `.gitmodules` (100644) AND `libs/sub` gitlink (160000).
    let index = Index::load(super_dir.join(".libra/index")).expect("load parent index");
    let gm_entry = index.get(".gitmodules", 0).expect(".gitmodules staged");
    assert_eq!(gm_entry.mode, 0o100644);
    let gitlink = index.get("libs/sub", 0).expect("gitlink staged");
    assert_eq!(gitlink.mode, 0o160000);
    assert_eq!(gitlink.hash.to_string(), c2);

    // Commit the superproject with the submodule gitlink.
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add submodule libs/sub", "--no-verify"],
            &super_dir,
        ),
        "commit submodule addition",
    );

    // Default `submodule` (status) succeeds cleanly.
    run_submodule_in(&super_dir, &[])
        .await
        .expect("default submodule status");
    run_submodule_in(&super_dir, &["status", "--cached", "--recursive"])
        .await
        .expect("submodule status --cached --recursive");
}

#[tokio::test]
#[serial(cwd)]
async fn gaw04_lib_tc0660_shallow_recommended_and_clone_recurse_submodules() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    let (_c1, c2) = create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "sub"])
        .await
        .expect("add sub");

    // Mark `submodule.sub.shallow = true` in `.gitmodules` (t5614-clone-submodules-shallow.sh#8 / TC-0660).
    let mut gm = Gitmodules::load_from_worktree(&super_dir).expect("load .gitmodules");
    gm.find_by_path_mut("sub").expect("sub entry").shallow = Some(true);
    gm.write_to_worktree(&super_dir).expect("write .gitmodules");
    assert_cli_success(
        &run_libra_command(&["add", ".gitmodules"], &super_dir),
        "stage updated .gitmodules",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add shallow-recommended sub", "--no-verify"],
            &super_dir,
        ),
        "commit super",
    );

    let super_url = format!("file://{}", super_dir.display());

    // 1. `clone --recurse-submodules` honors `.gitmodules` `shallow = true` -> 1 commit in sub.
    let cl_default = root.path().join("cl-default");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--recurse-submodules",
                &super_url,
                cl_default.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --recurse-submodules",
    );
    assert!(cl_default.join("sub/sub.txt").is_file());
    let count_default =
        run_libra_command(&["rev-list", "--count", "HEAD"], &cl_default.join("sub"));
    assert_cli_success(&count_default, "rev-list count default");
    assert_eq!(
        String::from_utf8_lossy(&count_default.stdout).trim(),
        "1",
        "recommended shallow submodule should default to depth=1"
    );

    // 2. TC-0660 (t5614#8): `clone` + `submodule update --init --no-recommend-shallow`
    // fetches FULL history (2 commits) despite `submodule.sub.shallow = true`.
    let cl_unshallow = root.path().join("cl-unshallow");
    assert_cli_success(
        &run_libra_command(
            &["clone", &super_url, cl_unshallow.to_str().unwrap()],
            root.path(),
        ),
        "plain clone super",
    );
    run_submodule_in(
        &cl_unshallow,
        &["update", "--init", "--no-recommend-shallow"],
    )
    .await
    .expect("submodule update --init --no-recommend-shallow");
    let count_full = run_libra_command(&["rev-list", "--count", "HEAD"], &cl_unshallow.join("sub"));
    assert_cli_success(&count_full, "rev-list count full");
    assert_eq!(
        String::from_utf8_lossy(&count_full.stdout).trim(),
        "2",
        "TC-0660: --no-recommend-shallow must fetch full unshallow history"
    );
    let sub_head = run_libra_command(&["rev-parse", "HEAD"], &cl_unshallow.join("sub"));
    assert_eq!(String::from_utf8_lossy(&sub_head.stdout).trim(), c2);

    // 3. Unshallowing an ALREADY shallow submodule via `submodule update --no-recommend-shallow`.
    run_submodule_in(&cl_default, &["update", "--no-recommend-shallow"])
        .await
        .expect("unshallow existing shallow submodule");
    let count_after_unshallow =
        run_libra_command(&["rev-list", "--count", "HEAD"], &cl_default.join("sub"));
    assert_cli_success(&count_after_unshallow, "rev-list count after unshallow");
    assert_eq!(
        String::from_utf8_lossy(&count_after_unshallow.stdout).trim(),
        "2",
        "submodule update --no-recommend-shallow must unshallow an existing shallow submodule"
    );

    // 4. `clone --recurse-submodules --shallow-submodules` forces depth=1 even without shallow=true.
    let cl_forced = root.path().join("cl-shallow-forced");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--recurse-submodules",
                "--shallow-submodules",
                &super_url,
                cl_forced.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --recurse-submodules --shallow-submodules",
    );
    let count_forced = run_libra_command(&["rev-list", "--count", "HEAD"], &cl_forced.join("sub"));
    assert_cli_success(&count_forced, "rev-list count forced shallow");
    assert_eq!(String::from_utf8_lossy(&count_forced.stdout).trim(), "1");
}

#[tokio::test]
#[serial(cwd)]
async fn gaw04_lib_submodule_foreach_sync_set_url_branch_summary_deinit_absorb() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    let (_c1, c2) = create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "sub"])
        .await
        .expect("submodule add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_dir),
        "commit super",
    );

    // 1. `foreach` exports `$name`, `$sm_path`, `$displaypath`, `$sha1`, `$toplevel`.
    let marker = root.path().join("foreach-env.txt");
    let cmd = format!(
        "printf '%s|%s|%s|%s|%s' \"$name\" \"$sm_path\" \"$displaypath\" \"$sha1\" \"$toplevel\" > '{}'",
        marker.display()
    );
    run_submodule_in(&super_dir, &["foreach", "--quiet", &cmd])
        .await
        .expect("submodule foreach");
    let recorded = fs::read_to_string(&marker).expect("read foreach output");
    let canonical_super = libra::utils::util::normalize_canonical_path(
        fs::canonicalize(&super_dir).expect("canonical super"),
    );
    assert!(
        !recorded.contains(r"\\?\"),
        "foreach toplevel must not leak a Windows verbatim prefix: {recorded:?}"
    );
    assert_eq!(
        recorded,
        format!("sub|sub|sub|{c2}|{}", canonical_super.display())
    );

    // Non-zero command in `foreach` fails cleanly.
    let err = run_submodule_in(&super_dir, &["foreach", "exit 7"])
        .await
        .expect_err("failing foreach script must return error");
    assert_eq!(err.exit_code(), 7);

    // 2. `set-branch` updates and resets branch in `.gitmodules`.
    run_submodule_in(&super_dir, &["set-branch", "-b", "release", "sub"])
        .await
        .expect("set-branch -b release");
    let gm = Gitmodules::load_from_worktree(&super_dir).expect("reload .gitmodules");
    assert_eq!(
        gm.find_by_path("sub").and_then(|e| e.branch.as_deref()),
        Some("release")
    );
    run_submodule_in(&super_dir, &["set-branch", "--default", "sub"])
        .await
        .expect("set-branch --default");
    let gm = Gitmodules::load_from_worktree(&super_dir).expect("reload .gitmodules");
    assert_eq!(
        gm.find_by_path("sub").and_then(|e| e.branch.as_deref()),
        None
    );

    // 3. `set-url` + `sync` updates `.gitmodules`, parent config, and submodule `remote.origin.url`.
    let new_url = format!("file://{}/", sub_src.display());
    run_submodule_in(&super_dir, &["set-url", "sub", &new_url])
        .await
        .expect("set-url");
    let gm = Gitmodules::load_from_worktree(&super_dir).expect("reload .gitmodules");
    assert_eq!(gm.find_by_path("sub").unwrap().url, new_url);
    let sub_origin = run_libra_command(
        &["config", "--get", "remote.origin.url"],
        &super_dir.join("sub"),
    );
    assert_cli_success(&sub_origin, "read synced submodule origin url");
    assert_eq!(String::from_utf8_lossy(&sub_origin.stdout).trim(), new_url);

    // 4. `summary` runs cleanly.
    run_submodule_in(&super_dir, &["summary"])
        .await
        .expect("submodule summary");

    // 5. `absorbgitdirs` relocates `sub/.libra` -> `super/.libra/modules/sub` with gitdir pointer.
    run_submodule_in(&super_dir, &["absorbgitdirs"])
        .await
        .expect("absorbgitdirs");
    assert!(
        super_dir.join("sub/.libra").is_file(),
        "sub/.libra must become a gitdir pointer file after absorbgitdirs"
    );
    assert!(
        super_dir.join(".libra/modules/sub/objects").is_dir(),
        "absorbed submodule storage must reside under .libra/modules/sub"
    );
    assert_cli_success(
        &run_libra_command(&["status"], &super_dir.join("sub")),
        "status inside absorbed submodule",
    );

    // 6. `deinit` refuses dirty worktree without `-f` and succeeds with `-f`.
    fs::write(super_dir.join("sub/dirty.txt"), "dirty\n").expect("make sub dirty");
    assert!(
        run_submodule_in(&super_dir, &["deinit", "sub"])
            .await
            .is_err(),
        "deinit without -f must refuse dirty submodule"
    );
    run_submodule_in(&super_dir, &["deinit", "-f", "sub"])
        .await
        .expect("deinit -f sub");
    assert!(
        !super_dir.join("sub/.libra").exists(),
        "deinit must clear submodule worktree contents"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn gaw04_lib_submodule_rejects_traversal_and_unsafe_urls() {
    let root = tempdir().expect("tempdir");
    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );

    assert!(
        run_submodule_in(
            &super_dir,
            &["add", "https://example.com/a.git", "../escape"]
        )
        .await
        .is_err(),
        "path traversal '..' must be rejected"
    );
    assert!(
        run_submodule_in(
            &super_dir,
            &["add", "https://example.com/a.git", ".git/sub"]
        )
        .await
        .is_err(),
        "'.git' path segment must be rejected"
    );
    assert!(
        run_submodule_in(&super_dir, &["add", "--", "--upload-pack=evil", "sub"])
            .await
            .is_err(),
        "leading-dash option-injection URL must be rejected"
    );
}

/// CLI subprocess test for `libra submodule` (requires coordinator `src/cli.rs`
/// join-pass wiring `Commands::Submodule` and removing `"submodule"` from
/// `DECLINED_TOP_LEVEL_COMMANDS`).
#[test]
fn gaw04_cli_submodule_help_and_end_to_end() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);

    let help = run_libra_command(&["submodule", "--help"], &super_dir);
    assert_cli_success(&help, "libra submodule --help");
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("EXAMPLES:"));

    let sub_url = format!("file://{}", sub_src.display());
    assert_cli_success(
        &run_libra_command(&["submodule", "add", &sub_url, "sub"], &super_dir),
        "libra submodule add",
    );
    let status = run_libra_command(&["submodule", "status"], &super_dir);
    assert_cli_success(&status, "libra submodule status");
    assert!(String::from_utf8_lossy(&status.stdout).contains(" sub"));
}

#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p1_3_deinit_refuses_non_repo_dir_without_force_and_preserves_files() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);

    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "sub"])
        .await
        .expect("submodule add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_dir),
        "commit super",
    );

    // Clear the submodule checkout so `sub/` becomes an empty non-repository directory.
    run_submodule_in(&super_dir, &["deinit", "-f", "sub"])
        .await
        .expect("initial deinit -f");
    run_submodule_in(&super_dir, &["init"])
        .await
        .expect("re-init submodule");

    // Empty non-repository directory succeeds cleanly without `-f` and remains intact.
    run_submodule_in(&super_dir, &["deinit", "sub"])
        .await
        .expect("deinit on empty non-repo dir should succeed without -f");
    assert!(super_dir.join("sub").is_dir());

    // Place ordinary user files inside the non-repository directory `sub/`.
    run_submodule_in(&super_dir, &["init"])
        .await
        .expect("re-init submodule again");
    let user_file = super_dir.join("sub/important.txt");
    let nested_file = super_dir.join("sub/nested/notes.txt");
    fs::create_dir_all(nested_file.parent().expect("nested parent")).expect("mkdir nested");
    fs::write(&user_file, "do-not-delete\n").expect("write user file");
    fs::write(&nested_file, "nested-important\n").expect("write nested file");

    // Without `-f`, `deinit` must refuse fail-closed and preserve every user file.
    let err = run_submodule_in(&super_dir, &["deinit", "sub"])
        .await
        .expect_err("deinit without -f must refuse non-empty non-repo directory");
    assert!(
        err.to_string().contains("not a submodule repository") || err.to_string().contains("-f"),
        "error should explain why deinit refused: {err}"
    );
    assert_eq!(
        fs::read_to_string(&user_file).expect("user file preserved"),
        "do-not-delete\n"
    );
    assert_eq!(
        fs::read_to_string(&nested_file).expect("nested file preserved"),
        "nested-important\n"
    );

    // With `-f`, `deinit` clears the directory explicitly.
    run_submodule_in(&super_dir, &["deinit", "-f", "sub"])
        .await
        .expect("deinit -f should clear non-repo directory when forced");
    assert!(!user_file.exists());
    assert!(!nested_file.exists());
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p1_4_deinit_rejects_symlink_path_components_and_never_follows_symlinks() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("tempdir");
    let outside = root.path().join("outside-target");
    fs::create_dir_all(outside.join("sub")).expect("mkdir outside/sub");
    let outside_leaf = outside.join("keep.txt");
    let outside_nested = outside.join("sub/secret.txt");
    fs::write(&outside_leaf, "keep-outside\n").expect("write outside keep");
    fs::write(&outside_nested, "keep-nested\n").expect("write outside secret");

    // Case 1: Symlink replaces the submodule directory component itself (`sub -> outside`).
    let super_dir = root.path().join("super-symlink");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    let mut gm = Gitmodules::default();
    gm.upsert(SubmoduleEntry::new(
        "sub",
        "sub",
        "https://example.com/sub.git",
    ))
    .expect("upsert sub");
    gm.upsert(SubmoduleEntry::new(
        "libs/sub",
        "libs/sub",
        "https://example.com/sub2.git",
    ))
    .expect("upsert libs/sub");
    gm.write_to_worktree(&super_dir).expect("write .gitmodules");
    symlink(&outside, super_dir.join("sub")).expect("symlink sub -> outside");
    symlink(&outside, super_dir.join("libs")).expect("symlink libs -> outside");

    assert!(
        run_submodule_in(&super_dir, &["deinit", "sub"])
            .await
            .is_err(),
        "deinit must reject symlinked submodule path"
    );
    assert!(
        run_submodule_in(&super_dir, &["deinit", "-f", "sub"])
            .await
            .is_err(),
        "deinit -f must reject symlinked submodule path"
    );
    assert!(
        run_submodule_in(&super_dir, &["deinit", "-f", "libs/sub"])
            .await
            .is_err(),
        "deinit -f must reject symlinked intermediate directory component"
    );
    assert_eq!(
        fs::read_to_string(&outside_leaf).expect("outside leaf untouched"),
        "keep-outside\n"
    );
    assert_eq!(
        fs::read_to_string(&outside_nested).expect("outside nested untouched"),
        "keep-nested\n"
    );

    // Case 2: Symlink INSIDE a real submodule directory is unlinked without touching its target.
    let sub_src = root.path().join("real-sub-src");
    create_two_commit_libra_repo(&sub_src);
    let super_real = root.path().join("super-real");
    fs::create_dir_all(&super_real).expect("mkdir super-real");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_real),
        "init super-real",
    );
    configure_user(&super_real);
    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_real, &["add", &sub_url, "real_sub"])
        .await
        .expect("add real_sub");
    symlink(&outside, super_real.join("real_sub/escape_link")).expect("symlink inside submodule");

    run_submodule_in(&super_real, &["deinit", "-f", "real_sub"])
        .await
        .expect("deinit -f real_sub with internal symlink");
    assert!(
        !super_real.join("real_sub/escape_link").exists(),
        "internal symlink entry itself should be removed"
    );
    assert_eq!(
        fs::read_to_string(&outside_leaf).expect("outside leaf still untouched"),
        "keep-outside\n"
    );
    assert_eq!(
        fs::read_to_string(&outside_nested).expect("outside nested still untouched"),
        "keep-nested\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p1_6_update_remote_fails_closed_on_missing_branch_and_resolves_remote_head() {
    let root = tempdir().expect("tempdir");

    // Create remote submodule whose default branch is `trunk` (NOT `main` or `master`).
    let sub_src = root.path().join("sub-trunk");
    fs::create_dir_all(&sub_src).expect("mkdir sub-trunk");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false", "-b", "trunk"], &sub_src),
        "init sub-trunk on trunk",
    );
    configure_user(&sub_src);
    fs::write(sub_src.join("f.txt"), "trunk-1\n").expect("write trunk-1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &sub_src), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "trunk c1", "--no-verify"], &sub_src),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub_src).stdout)
        .trim()
        .to_string();

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false", "-b", "main"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "sub"])
        .await
        .expect("add sub");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add sub at c1", "--no-verify"],
            &super_dir,
        ),
        "commit super",
    );

    // Advance remote `trunk` to `c2`, and create a `feature` branch with `c3`.
    fs::write(sub_src.join("f.txt"), "trunk-2\n").expect("write trunk-2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &sub_src), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "trunk c2", "--no-verify"], &sub_src),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub_src).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "feature"], &sub_src),
        "checkout feature in sub_src",
    );
    fs::write(sub_src.join("f.txt"), "feature-3\n").expect("write feature-3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &sub_src), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature c3", "--no-verify"], &sub_src),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub_src).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "trunk"], &sub_src),
        "return sub_src HEAD to trunk",
    );

    // 1. Missing configured branch must FAIL CLOSED instead of keeping stale gitlink `c1`.
    run_submodule_in(
        &super_dir,
        &["set-branch", "-b", "nonexistent-branch", "sub"],
    )
    .await
    .expect("set-branch nonexistent");
    let missing_err = run_submodule_in(&super_dir, &["update", "--remote", "sub"])
        .await
        .expect_err("update --remote with missing branch must fail closed");
    assert!(
        missing_err.to_string().contains("nonexistent-branch"),
        "error must name missing branch: {missing_err}"
    );
    let head_after_err = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD"], &super_dir.join("sub")).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        head_after_err, c1,
        "stale gitlink must stay unchanged on error"
    );

    // 2. Unconfigured branch resolves remote HEAD symref (`trunk`, NOT `main`/`master`).
    run_submodule_in(&super_dir, &["set-branch", "--default", "sub"])
        .await
        .expect("set-branch --default");
    run_submodule_in(&super_dir, &["update", "--remote", "sub"])
        .await
        .expect("update --remote using remote HEAD symref 'trunk'");
    let head_after_remote = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD"], &super_dir.join("sub")).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        head_after_remote, c2,
        "update --remote must resolve remote HEAD symref ('trunk') to c2"
    );

    // 3. `branch = .` tracks superproject's current branch (`feature` -> `c3`),
    //    and fails closed when superproject HEAD is detached.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "feature"], &super_dir),
        "switch superproject to feature branch",
    );
    run_submodule_in(&super_dir, &["set-branch", "-b", ".", "sub"])
        .await
        .expect("set-branch -b .");
    run_submodule_in(&super_dir, &["update", "--remote", "sub"])
        .await
        .expect("update --remote with branch='.' on matching superproject branch");
    let head_after_dot = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD"], &super_dir.join("sub")).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        head_after_dot, c3,
        "branch='.' must track superproject's current branch 'feature'"
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", "HEAD"], &super_dir),
        "detach superproject HEAD",
    );
    let detached_err = run_submodule_in(&super_dir, &["update", "--remote", "sub"])
        .await
        .expect_err("branch='.' on detached superproject HEAD must fail closed");
    assert!(
        detached_err.to_string().contains("detached"),
        "error must report detached superproject HEAD: {detached_err}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p1_7_corrupt_config_store_fails_closed_instead_of_bypassing_update_none() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    let sub_url = format!("file://{}", sub_src.display());
    assert_cli_success(
        &run_libra_command(&["submodule", "add", &sub_url, "sub"], &super_dir),
        "add sub",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_dir),
        "commit super",
    );

    // Clone superproject without populating submodules, then configure `submodule.sub.update = none`.
    let cl = root.path().join("cl");
    let super_url = format!("file://{}", super_dir.display());
    assert_cli_success(
        &run_libra_command(
            &["clone", &super_url, cl.to_str().expect("utf8 path")],
            root.path(),
        ),
        "clone super",
    );
    assert_cli_success(
        &run_libra_command(&["submodule", "init"], &cl),
        "submodule init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "submodule.sub.update", "none"], &cl),
        "set submodule.sub.update=none",
    );

    // Healthy config store respects `update = none` and leaves `sub/` unpopulated.
    assert_cli_success(
        &run_libra_command(&["submodule", "update"], &cl),
        "healthy update with update=none",
    );
    assert!(
        !cl.join("sub/sub.txt").exists(),
        "update=none must skip populating submodule"
    );

    // Corrupt the repository config store (handles both SQLite and pure-Redb backends).
    let sqlite_db = cl.join(".libra/libra.db");
    if sqlite_db.exists() {
        fs::write(&sqlite_db, b"corrupt-sqlite-header-bytes").expect("corrupt sqlite db");
    } else {
        let redb_dir = cl.join(".libra/redb");
        let mut corrupted_any = false;
        for entry in fs::read_dir(&redb_dir).expect("read .libra/redb") {
            let path = entry.expect("redb entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("redb") {
                fs::write(&path, b"corrupt-redb-store-bytes").expect("corrupt redb file");
                corrupted_any = true;
            }
        }
        assert!(corrupted_any, "expected at least one .redb file to corrupt");
    }

    // Invoke `submodule::execute_safe` directly so we test `submodule.rs` fail-closed handling
    // directly (all setup ran via subprocesses, so no in-process connection is cached).
    let err = run_submodule_in(&cl, &["update"])
        .await
        .expect_err("corrupt config store must fail closed on submodule update");
    assert!(
        !err.to_string().is_empty(),
        "corrupt config store error must be non-empty"
    );
    assert!(
        !cl.join("sub/sub.txt").exists(),
        "corrupt config store must NOT bypass update=none and populate submodule"
    );
}

#[test]
fn codex_r1_p1_8_mutating_submodule_commands_record_operations_in_central_boundary() {
    fn op_log_entries(repo: &Path) -> Vec<serde_json::Value> {
        let out = run_libra_command(&["--json", "op", "log", "-n", "100"], repo);
        assert_cli_success(&out, "libra --json op log");
        let envelope: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse op log json");
        envelope["data"]["operations"]
            .as_array()
            .cloned()
            .expect("operations array in op log json")
    }

    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    fs::write(super_dir.join("README.md"), "root\n").expect("write readme");
    assert_cli_success(
        &run_libra_command(&["add", "README.md"], &super_dir),
        "add readme",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &super_dir),
        "commit initial",
    );

    let count_before_add = op_log_entries(&super_dir).len();

    // 1. `submodule add` records an operation.
    let sub_url = format!("file://{}", sub_src.display());
    assert_cli_success(
        &run_libra_command(&["submodule", "add", &sub_url, "sub"], &super_dir),
        "cli submodule add",
    );
    let after_add = op_log_entries(&super_dir);
    assert!(
        after_add.len() > count_before_add,
        "submodule add must record an operation under the central operation boundary"
    );

    // 2. `submodule set-url` records an operation.
    let new_url = format!("file://{}/", sub_src.display());
    assert_cli_success(
        &run_libra_command(&["submodule", "set-url", "sub", &new_url], &super_dir),
        "cli submodule set-url",
    );
    let after_set_url = op_log_entries(&super_dir);
    assert!(
        after_set_url.len() > after_add.len(),
        "submodule set-url must record an operation under the central operation boundary"
    );

    // 3. `submodule deinit -f` + `submodule init` + `submodule update` record operations.
    assert_cli_success(
        &run_libra_command(&["submodule", "deinit", "-f", "sub"], &super_dir),
        "cli submodule deinit -f",
    );
    let after_deinit = op_log_entries(&super_dir);
    assert!(
        after_deinit.len() > after_set_url.len(),
        "submodule deinit must record an operation"
    );

    assert_cli_success(
        &run_libra_command(&["submodule", "init"], &super_dir),
        "cli submodule init",
    );
    let after_init = op_log_entries(&super_dir);
    assert!(
        after_init.len() > after_deinit.len(),
        "submodule init must record an operation"
    );

    assert_cli_success(
        &run_libra_command(&["submodule", "update"], &super_dir),
        "cli submodule update",
    );
    let after_update = op_log_entries(&super_dir);
    assert!(
        after_update.len() > after_init.len(),
        "submodule update must record an operation"
    );

    // 4. `submodule foreach` executes cleanly through the CLI without deadlock.
    let marker = root.path().join("foreach-cli.txt");
    let cmd = format!("printf '%s' \"$sm_path\" > '{}'", marker.display());
    assert_cli_success(
        &run_libra_command(&["submodule", "foreach", "--quiet", &cmd], &super_dir),
        "cli submodule foreach",
    );
    assert_eq!(
        fs::read_to_string(&marker).expect("read foreach cli marker"),
        "sub"
    );

    // 5. Read-only `submodule status` and `submodule summary` must NOT add new operations.
    let count_before_readonly = op_log_entries(&super_dir).len();
    assert_cli_success(
        &run_libra_command(&["submodule", "status"], &super_dir),
        "cli submodule status",
    );
    assert_cli_success(
        &run_libra_command(&["submodule", "summary"], &super_dir),
        "cli submodule summary",
    );
    assert_eq!(
        op_log_entries(&super_dir).len(),
        count_before_readonly,
        "read-only submodule status/summary must not append operation log entries"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p2_1_status_and_summary_reject_traversal_and_symlink_gitlinks() {
    let root = tempdir().expect("tempdir");
    let outside_repo = root.path().join("outside-repo");
    let (_c1, outside_head) = create_two_commit_libra_repo(&outside_repo);
    let outside_oid = ObjectHash::from_str(&outside_head).expect("parse outside oid");

    // Case 1: Crafted traversal gitlink (`../outside-repo`) in index.
    let super_trav = root.path().join("super-trav");
    fs::create_dir_all(&super_trav).expect("mkdir super-trav");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_trav),
        "init super-trav",
    );
    let idx_path = super_trav.join(".libra/index");
    let mut index = Index::new();
    let mut gl = IndexEntry::new_from_blob("../outside-repo".to_string(), outside_oid, 0);
    gl.mode = 0o160000;
    index.add(gl);
    index.save(&idx_path).expect("save crafted traversal index");

    assert!(
        run_submodule_in(&super_trav, &["status"]).await.is_err(),
        "submodule status must fail closed on traversal gitlink path"
    );
    assert!(
        run_submodule_in(&super_trav, &["summary"]).await.is_err(),
        "submodule summary must fail closed on traversal gitlink path"
    );
    assert!(
        run_submodule_in(&super_trav, &["summary", "--cached"])
            .await
            .is_err(),
        "submodule summary --cached must fail closed on traversal gitlink path"
    );

    // Case 2 (Unix): Symlink inside worktree pointing to an external repository.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let super_sym = root.path().join("super-sym");
        fs::create_dir_all(&super_sym).expect("mkdir super-sym");
        assert_cli_success(
            &run_libra_command(&["init", "--vault=false"], &super_sym),
            "init super-sym",
        );
        symlink(&outside_repo, super_sym.join("ext_sub")).expect("symlink ext_sub -> outside_repo");

        let sym_idx_path = super_sym.join(".libra/index");
        let mut sym_index = Index::new();
        let mut sym_gl = IndexEntry::new_from_blob("ext_sub".to_string(), outside_oid, 0);
        sym_gl.mode = 0o160000;
        sym_index.add(sym_gl);
        sym_index
            .save(&sym_idx_path)
            .expect("save crafted symlink index");

        assert!(
            run_submodule_in(&super_sym, &["status"]).await.is_err(),
            "submodule status must fail closed on symlink gitlink path"
        );
        assert!(
            run_submodule_in(&super_sym, &["summary"]).await.is_err(),
            "submodule summary must fail closed on symlink gitlink path"
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p2_13_summary_validates_limit_and_bounds_output() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "sub"])
        .await
        .expect("add sub");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_dir),
        "commit super",
    );

    // Add two new commits inside `super_dir/sub` so summary has 2 commits to report.
    let sub_wt = super_dir.join("sub");
    configure_user(&sub_wt);
    for idx in 1..=2 {
        fs::write(sub_wt.join("extra.txt"), format!("extra-{idx}\n")).expect("write extra");
        assert_cli_success(
            &run_libra_command(&["add", "extra.txt"], &sub_wt),
            "add extra",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "commit",
                    "-m",
                    &format!("extra commit {idx}"),
                    "--no-verify",
                ],
                &sub_wt,
            ),
            "commit extra",
        );
    }

    // Excessive `--summary-limit` must be rejected with usage error.
    let err = run_submodule_in(&super_dir, &["summary", "--summary-limit", "10001"])
        .await
        .expect_err("--summary-limit above maximum must be rejected");
    assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);

    // Explicit `--summary-limit 1` bounds output to 1 commit.
    let limited = run_libra_command(
        &["--json", "submodule", "summary", "--summary-limit", "1"],
        &super_dir,
    );
    assert_cli_success(&limited, "submodule summary --summary-limit 1");
    let envelope: serde_json::Value =
        serde_json::from_slice(&limited.stdout).expect("parse summary json");
    let commits = envelope["data"]["entries"][0]["commits"]
        .as_array()
        .expect("commits array");
    assert_eq!(
        commits.len(),
        1,
        "summary limit 1 must cap returned commits"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn codex_r1_p2_14_summary_fails_closed_on_missing_or_corrupt_commit_object() {
    let root = tempdir().expect("tempdir");
    let sub_src = root.path().join("sub-src");
    create_two_commit_libra_repo(&sub_src);

    let super_dir = root.path().join("super");
    fs::create_dir_all(&super_dir).expect("mkdir super");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &super_dir),
        "init super",
    );
    configure_user(&super_dir);
    let sub_url = format!("file://{}", sub_src.display());
    run_submodule_in(&super_dir, &["add", &sub_url, "sub"])
        .await
        .expect("add sub");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_dir),
        "commit super",
    );

    // Create a new loose commit in `super_dir/sub` so `summary` must walk from it to old gitlink.
    let sub_wt = super_dir.join("sub");
    configure_user(&sub_wt);
    fs::write(sub_wt.join("new.txt"), "new-commit\n").expect("write new");
    assert_cli_success(&run_libra_command(&["add", "new.txt"], &sub_wt), "add new");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "new sub commit", "--no-verify"], &sub_wt),
        "commit new",
    );
    let new_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub_wt).stdout)
            .trim()
            .to_string();

    // Healthy summary succeeds before corruption.
    run_submodule_in(&super_dir, &["summary"])
        .await
        .expect("healthy summary should succeed");

    let loose_obj = sub_wt
        .join(".libra/objects")
        .join(&new_oid[..2])
        .join(&new_oid[2..]);
    assert!(
        loose_obj.is_file(),
        "expected new commit to be stored as loose object at {}",
        loose_obj.display()
    );

    // 1. Corrupt commit object must return an explicit error naming submodule and commit OID.
    fs::write(&loose_obj, b"corrupt-non-zlib-commit-object").expect("corrupt loose commit");
    let corrupt_err = run_submodule_in(&super_dir, &["summary"])
        .await
        .expect_err("summary must fail closed on corrupt commit object");
    let corrupt_msg = corrupt_err.to_string();
    assert!(
        corrupt_msg.contains("sub") && corrupt_msg.contains(&new_oid),
        "corrupt commit error must identify submodule and commit OID: {corrupt_msg}"
    );

    // 2. Missing commit object must also return an explicit error naming submodule and commit OID.
    fs::remove_file(&loose_obj).expect("delete loose commit");
    let missing_err = run_submodule_in(&super_dir, &["summary"])
        .await
        .expect_err("summary must fail closed on missing commit object");
    let missing_msg = missing_err.to_string();
    assert!(
        missing_msg.contains("sub") && missing_msg.contains(&new_oid),
        "missing commit error must identify submodule and commit OID: {missing_msg}"
    );
}
