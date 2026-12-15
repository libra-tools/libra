//! FUSE worktree tests (feature-gated).

use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
};

use libra::{
    exec_async,
    utils::{fuse, test, util},
};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

#[derive(Debug, serde::Deserialize)]
struct FuseState {
    #[serde(alias = "entries")]
    worktrees: Vec<FuseEntry>,
}

#[derive(Debug, serde::Deserialize)]
struct FuseEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mount_id: Option<String>,
    path: String,
    branch: String,
    upper_dir: String,
    lower_dirs: Vec<String>,
    locked: bool,
}

fn default_fuse_workspace(repo: &Path, name: &str) -> PathBuf {
    repo.join(".libra/worktree/fuse")
        .join(name)
        .join("workspace")
}

fn fuse_state_path() -> std::path::PathBuf {
    util::storage_path().join("worktrees-fuse.json")
}

fn read_fuse_state() -> FuseState {
    let data = fs::read_to_string(fuse_state_path()).expect("worktrees-fuse.json should exist");
    serde_json::from_str(&data).expect("fuse state should be valid json")
}

fn can_run_fuse_tests() -> bool {
    let requested = std::env::var("LIBRA_RUN_FUSE_TESTS")
        .ok()
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "on"))
        .unwrap_or(false);
    if requested {
        #[cfg(target_os = "linux")]
        assert!(
            Path::new("/dev/fuse").exists(),
            "LIBRA_RUN_FUSE_TESTS requires a host with /dev/fuse available"
        );

        #[cfg(target_os = "macos")]
        assert!(
            Path::new("/Library/Filesystems/macfuse.fs/Contents/Resources/mount_macfuse").exists(),
            "LIBRA_RUN_FUSE_TESTS requires macFUSE to be installed"
        );
    }
    requested
}

fn try_write_probe(path: &Path) -> bool {
    let probe = path.join(".libra-fuse-probe");
    if fs::write(&probe, b"probe").is_err() {
        return false;
    }
    let _ = fs::remove_file(&probe);
    true
}

#[cfg(target_os = "linux")]
fn is_mounted(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    let target = path.to_string_lossy().to_string();
    content.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.len() >= 5 && fields[4].replace("\\040", " ") == target
    })
}

#[cfg(target_os = "macos")]
fn is_mounted(path: &Path) -> bool {
    macos_mount_status(path).unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn macos_mount_status(path: &Path) -> std::io::Result<bool> {
    use std::{
        ffi::{CString, OsString},
        os::unix::ffi::{OsStrExt, OsStringExt},
    };

    let path_arg = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "mount path contains NUL")
    })?;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: path is NUL-terminated and stats points to writable storage.
    if unsafe { libc::statfs(path_arg.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: statfs succeeded and initialized the structure.
    let stats = unsafe { stats.assume_init() };
    let fs_type: Vec<u8> = stats
        .f_fstypename
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    if !matches!(fs_type.as_slice(), b"macfuse" | b"osxfuse") {
        return Ok(false);
    }
    let mount_name: Vec<u8> = stats
        .f_mntonname
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    let mount_root = PathBuf::from(OsString::from_vec(mount_name));
    Ok(fs::canonicalize(path)? == fs::canonicalize(mount_root)?)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn is_mounted(path: &Path) -> bool {
    fuse::is_mount_active(path)
}

struct FuseMountCleanup {
    paths: Vec<PathBuf>,
}

impl FuseMountCleanup {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self { paths }
    }
}

impl Drop for FuseMountCleanup {
    fn drop(&mut self) {
        for path in &self.paths {
            #[cfg(target_os = "macos")]
            let should_unmount = macos_mount_status(path).unwrap_or(true);
            #[cfg(not(target_os = "macos"))]
            let should_unmount = is_mounted(path);
            if should_unmount {
                let _ = fuse::force_unmount_path(path);
            }
        }
    }
}

fn run_fuse_test<F, Fut>(name: &'static str, test: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
{
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("create FUSE test runtime");
            runtime.block_on(test());
        })
        .expect("spawn FUSE test thread")
        .join()
        .expect("FUSE test thread panicked");
}

/// The lower repository contains the FUSE mount itself. A real mount must
/// mask the entire common worktree container or it can reveal sibling
/// worktrees and recursively expose its own upper/mount directories.
#[test]
#[serial(cwd)]
#[ignore = "requires a Linux FUSE device or macFUSE and LIBRA_RUN_FUSE_TESTS=1"]
fn wd_fuse_live_mount_boundary() {
    std::thread::Builder::new()
        .name("wd-fuse-live".into())
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("create FUSE test runtime");
            runtime.block_on(async {
                assert!(
                    can_run_fuse_tests(),
                    "set LIBRA_RUN_FUSE_TESTS=1 for this live gate"
                );

                let repo_dir = tempdir().expect("create temp repo");
                test::setup_with_new_libra_in(repo_dir.path()).await;
                let _guard = test::ChangeDirGuard::new(repo_dir.path());
                let mount = default_fuse_workspace(repo_dir.path(), "wd-live");
                let _cleanup = FuseMountCleanup::new(vec![mount.clone()]);
                let sibling = repo_dir.path().join(".libra/worktree/linked/wd-private");
                fs::create_dir_all(&sibling).expect("create sibling worktree fixture");
                fs::write(sibling.join("secret.txt"), b"sibling data").expect("seed sibling data");

                exec_async(vec!["worktree", "add", "wd-live", "--fuse"])
                    .await
                    .expect("mount managed FUSE worktree");
                assert!(
                    is_mounted(&mount),
                    "managed workspace must be a real FUSE mount"
                );
                assert!(
                    try_write_probe(&mount),
                    "mounted workspace must support I/O"
                );
                assert!(
                    !mount
                        .join(".libra/worktree/linked/wd-private/secret.txt")
                        .exists(),
                    "FUSE lower must not reveal a sibling below the managed container"
                );
                assert!(
                    !mount.join(".libra/worktree/fuse/wd-live/upper").exists(),
                    "FUSE lower must not reveal its own upper directory"
                );
                let upper_mask = repo_dir
                    .path()
                    .join(".libra/worktree/fuse/wd-live/upper/.libra/worktree");
                let mask_entries: Vec<_> = fs::read_dir(&upper_mask)
                    .expect("read opaque upper container")
                    .map(|entry| {
                        entry
                            .expect("opaque marker entry")
                            .file_name()
                            .to_string_lossy()
                            .into_owned()
                    })
                    .collect();
                #[cfg(target_os = "macos")]
                assert_eq!(mask_entries, [".wh..wh..opq"]);
                #[cfg(not(target_os = "macos"))]
                assert!(mask_entries.is_empty(), "opaque upper must remain empty");

                exec_async(vec!["worktree", "remove", "wd-live"])
                    .await
                    .expect("unmount and unregister managed FUSE worktree");
                assert!(!is_mounted(&mount), "managed workspace must be unmounted");
                assert_eq!(
                    fs::read(sibling.join("secret.txt")).unwrap(),
                    b"sibling data"
                );
            });
        })
        .expect("spawn FUSE test thread")
        .join()
        .expect("FUSE test thread panicked");
}

#[test]
fn test_fuse_worktree_umount_json_reports_cleanup_without_repo() {
    let temp = tempdir().expect("create temp dir");
    let cleanup_root = temp
        .path()
        .join("libra-task-worktree-fuse-29353-019ddec6-de60-7383");
    let workspace = cleanup_root.join("workspace");
    fs::create_dir_all(&workspace).expect("create task workspace");
    let canonical_cleanup_root = cleanup_root.canonicalize().expect("canonical cleanup root");
    let canonical_workspace = workspace.canonicalize().expect("canonical workspace");
    let cleanup_arg = cleanup_root.to_string_lossy().to_string();

    let output = run_libra_command(
        &[
            "--json",
            "worktree",
            "umount",
            cleanup_arg.as_str(),
            "--cleanup",
        ],
        temp.path(),
    );

    assert_cli_success(&output, "json fuse worktree umount --cleanup");
    assert!(
        output.stderr.is_empty(),
        "json fuse worktree umount should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_json_stdout(&output);
    assert_eq!(parsed["command"], "worktree.umount");
    assert_eq!(
        parsed["data"]["mountpoint"],
        canonical_workspace.to_string_lossy().as_ref()
    );
    assert_eq!(parsed["data"]["unmounted"], true);
    assert_eq!(parsed["data"]["cleanup_requested"], true);
    assert_eq!(
        parsed["data"]["cleanup_root"],
        canonical_cleanup_root.to_string_lossy().as_ref()
    );
    assert_eq!(parsed["data"]["cleanup_root_removed"], true);
    assert!(
        !cleanup_root.exists(),
        "cleanup should remove the task worktree root"
    );
}

#[test]
fn managed_fuse_name_with_legacy_prefix_cannot_be_cleaned_as_a_task() {
    let temp = tempdir().expect("create temp dir");
    let managed = temp
        .path()
        .join(".libra/worktree/fuse/libra-task-worktree-fuse-collision");
    let workspace = managed.join("workspace");
    let upper = managed.join("upper");
    fs::create_dir_all(&workspace).expect("create workspace");
    fs::create_dir_all(&upper).expect("create upper");
    fs::write(upper.join("sentinel"), b"keep").expect("write upper sentinel");

    let output = run_libra_command(
        &[
            "worktree",
            "umount",
            workspace.to_str().expect("utf8 fixture"),
            "--cleanup",
        ],
        temp.path(),
    );
    assert!(!output.status.success(), "managed cleanup must be refused");
    assert_eq!(
        fs::read(upper.join("sentinel")).expect("upper kept"),
        b"keep"
    );
}

#[test]
#[serial(cwd)]
fn test_fuse_worktree_metadata_management() {
    run_fuse_test("fuse-metadata", fuse_worktree_metadata_management);
}

async fn fuse_worktree_metadata_management() {
    if !can_run_fuse_tests() {
        return;
    }

    let repo_dir = tempdir().expect("create temp repo");
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let _cleanup = FuseMountCleanup::new(vec![default_fuse_workspace(
        repo_dir.path(),
        "wt-fuse-meta",
    )]);

    if let Err(err) = exec_async(vec!["worktree", "add", "wt-fuse-meta", "--fuse"]).await {
        panic!("fuse add should succeed: {err}");
    }

    let mount_path = default_fuse_workspace(repo_dir.path(), "wt-fuse-meta");
    assert!(is_mounted(&mount_path), "FUSE workspace must be mounted");
    assert!(
        try_write_probe(&mount_path),
        "FUSE workspace must support I/O"
    );

    let state = read_fuse_state();
    assert_eq!(state.worktrees.len(), 1);
    let entry = &state.worktrees[0];
    assert!(entry.path.ends_with("wt-fuse-meta/workspace"));
    assert_eq!(entry.name.as_deref(), Some("wt-fuse-meta"));
    let mount_id = entry.mount_id.as_deref().expect("new mount binding");
    uuid::Uuid::parse_str(mount_id).expect("valid UUID mount binding");
    assert_eq!(
        fs::read_to_string(mount_path.join(".libra/worktree-mount-id"))
            .expect("mounted binding marker"),
        format!("{mount_id}\n")
    );
    assert!(!entry.upper_dir.is_empty());
    assert!(!entry.lower_dirs.is_empty());
    assert!(!entry.locked);

    exec_async(vec!["worktree", "remove", "wt-fuse-meta"])
        .await
        .expect("remove metadata test mount");
    assert!(!is_mounted(&mount_path));
}

#[test]
#[serial(cwd)]
fn test_fuse_worktree_add_list_remove_flow() {
    run_fuse_test("fuse-flow", fuse_worktree_add_list_remove_flow);
}

async fn fuse_worktree_add_list_remove_flow() {
    if !can_run_fuse_tests() {
        return;
    }

    let repo_dir = tempdir().expect("create temp repo");
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let _cleanup = FuseMountCleanup::new(vec![default_fuse_workspace(
        repo_dir.path(),
        "wt-fuse-flow",
    )]);

    if let Err(err) = exec_async(vec!["worktree", "add", "wt-fuse-flow", "--fuse"]).await {
        panic!("fuse add should succeed: {err}");
    }

    let mount_path = default_fuse_workspace(repo_dir.path(), "wt-fuse-flow");
    assert!(is_mounted(&mount_path), "FUSE workspace must be mounted");
    assert!(
        try_write_probe(&mount_path),
        "FUSE workspace must support I/O"
    );

    let list_output = run_libra_command(&["worktree", "list"], repo_dir.path());
    assert!(list_output.status.success(), "list should succeed");
    let stdout = String::from_utf8_lossy(&list_output.stdout);
    assert!(
        stdout.contains("wt-fuse-flow"),
        "list output should include fuse worktree: {stdout}"
    );

    if let Err(err) = exec_async(vec!["worktree", "remove", "wt-fuse-flow"]).await {
        panic!("fuse remove should succeed: {err}");
    }

    let state = read_fuse_state();
    assert!(state.worktrees.is_empty(), "fuse state should be cleaned");
}

#[test]
#[serial(cwd)]
fn test_fuse_worktree_list_json_includes_fuse_entry() {
    run_fuse_test("fuse-json", fuse_worktree_list_json_includes_fuse_entry);
}

async fn fuse_worktree_list_json_includes_fuse_entry() {
    if !can_run_fuse_tests() {
        return;
    }

    let repo_dir = tempdir().expect("create temp repo");
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let _cleanup = FuseMountCleanup::new(vec![default_fuse_workspace(
        repo_dir.path(),
        "wt-fuse-json",
    )]);

    if let Err(err) = exec_async(vec!["worktree", "add", "wt-fuse-json", "--fuse"]).await {
        panic!("fuse add should succeed: {err}");
    }

    let output = run_libra_command(&["--json", "worktree", "list"], repo_dir.path());
    assert_cli_success(&output, "json worktree list with fuse entry");
    assert!(
        output.stderr.is_empty(),
        "json worktree list should keep stderr clean: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = parse_json_stdout(&output);
    assert_eq!(parsed["command"], "worktree.list");
    let worktrees = parsed["data"]["worktrees"]
        .as_array()
        .expect("worktrees should be an array");
    let fuse_path = default_fuse_workspace(repo_dir.path(), "wt-fuse-json")
        .canonicalize()
        .unwrap();
    assert!(
        worktrees
            .iter()
            .any(|entry| entry["path"] == fuse_path.to_string_lossy().as_ref()),
        "json list should include FUSE worktree: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    exec_async(vec!["worktree", "remove", "wt-fuse-json"])
        .await
        .expect("remove JSON test mount");
}

#[test]
#[serial(cwd)]
fn test_fuse_multiple_worktrees_mount_and_access() {
    run_fuse_test("fuse-multiple", fuse_multiple_worktrees_mount_and_access);
}

async fn fuse_multiple_worktrees_mount_and_access() {
    if !can_run_fuse_tests() {
        return;
    }

    let repo_dir = tempdir().expect("create temp repo");
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let _cleanup = FuseMountCleanup::new(vec![
        default_fuse_workspace(repo_dir.path(), "wt-fuse-a"),
        default_fuse_workspace(repo_dir.path(), "wt-fuse-b"),
    ]);

    if let Err(err) = exec_async(vec!["worktree", "add", "wt-fuse-a", "--fuse"]).await {
        panic!("fuse add a should succeed: {err}");
    }
    if let Err(err) = exec_async(vec!["worktree", "add", "wt-fuse-b", "--fuse"]).await {
        panic!("fuse add b should succeed: {err}");
    }

    let a = default_fuse_workspace(repo_dir.path(), "wt-fuse-a");
    let b = default_fuse_workspace(repo_dir.path(), "wt-fuse-b");

    assert!(
        is_mounted(&a) && is_mounted(&b),
        "both workspaces must be mounted"
    );
    assert!(
        try_write_probe(&a) && try_write_probe(&b),
        "both workspaces must support I/O"
    );

    fs::write(a.join("only-a.txt"), b"a").expect("write a");
    fs::write(b.join("only-b.txt"), b"b").expect("write b");

    assert!(a.join("only-a.txt").exists());
    assert!(b.join("only-b.txt").exists());
    assert!(!a.join("only-b.txt").exists());
    assert!(!b.join("only-a.txt").exists());

    exec_async(vec!["worktree", "remove", "wt-fuse-b"])
        .await
        .expect("remove second FUSE worktree");
    exec_async(vec!["worktree", "remove", "wt-fuse-a"])
        .await
        .expect("remove first FUSE worktree");
    assert!(!is_mounted(&a) && !is_mounted(&b));
}

#[test]
#[serial(cwd)]
fn test_fuse_worktree_parallel_add_remove() {
    run_fuse_test("fuse-parallel", fuse_worktree_parallel_add_remove);
}

async fn fuse_worktree_parallel_add_remove() {
    if !can_run_fuse_tests() {
        return;
    }

    let repo_dir = tempdir().expect("create temp repo");
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let _cleanup = FuseMountCleanup::new(vec![
        default_fuse_workspace(repo_dir.path(), "wt-par-1"),
        default_fuse_workspace(repo_dir.path(), "wt-par-2"),
    ]);

    let (r1, r2) = tokio::join!(
        exec_async(vec!["worktree", "add", "wt-par-1", "--fuse"]),
        exec_async(vec!["worktree", "add", "wt-par-2", "--fuse"])
    );
    if let Err(err) = r1 {
        panic!("parallel add 1 should succeed: {err}");
    }
    if let Err(err) = r2 {
        panic!("parallel add 2 should succeed: {err}");
    }

    let state = read_fuse_state();
    assert_eq!(
        state.worktrees.len(),
        2,
        "parallel adds must preserve both entries"
    );

    let (d1, d2) = tokio::join!(
        exec_async(vec!["worktree", "remove", "wt-par-1"]),
        exec_async(vec!["worktree", "remove", "wt-par-2"])
    );
    if let Err(err) = d1 {
        panic!("parallel remove 1 should succeed: {err}");
    }
    if let Err(err) = d2 {
        panic!("parallel remove 2 should succeed: {err}");
    }
}

#[test]
#[serial(cwd)]
fn test_fuse_worktree_add_with_branch_and_create_branch() {
    run_fuse_test(
        "fuse-branch",
        fuse_worktree_add_with_branch_and_create_branch,
    );
}

async fn fuse_worktree_add_with_branch_and_create_branch() {
    if !can_run_fuse_tests() {
        return;
    }

    let repo_dir = tempdir().expect("create temp repo");
    test::setup_with_new_libra_in(repo_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(repo_dir.path());
    let _cleanup = FuseMountCleanup::new(vec![default_fuse_workspace(
        repo_dir.path(),
        "wt-fuse-branch",
    )]);

    fs::write(repo_dir.path().join("seed.txt"), "seed\n").expect("write seed");
    let add_output = run_libra_command(&["add", "seed.txt"], repo_dir.path());
    assert!(add_output.status.success(), "add should succeed");
    let commit_output =
        run_libra_command(&["commit", "-m", "seed", "--no-verify"], repo_dir.path());
    assert!(commit_output.status.success(), "commit should succeed");
    let seed_revision = run_libra_command(&["rev-parse", "HEAD"], repo_dir.path());
    assert!(seed_revision.status.success(), "resolve seed revision");
    let seed_revision = String::from_utf8(seed_revision.stdout)
        .expect("seed revision is UTF-8")
        .trim()
        .to_string();
    fs::write(repo_dir.path().join("seed.txt"), "later-commit\n")
        .expect("change source branch after seed");
    let add_output = run_libra_command(&["add", "seed.txt"], repo_dir.path());
    assert!(add_output.status.success(), "add later source revision");
    let commit_output = run_libra_command(
        &["commit", "-m", "later source", "--no-verify"],
        repo_dir.path(),
    );
    assert!(
        commit_output.status.success(),
        "commit later source revision"
    );
    let source_index = repo_dir.path().join(".libra/index");
    let index_before = fs::read(&source_index).expect("source index before overlay checkout");
    let source_root_before = util::working_dir();
    let source_storage_before = util::storage_path();
    fs::write(repo_dir.path().join("seed.txt"), "source-dirty\n").expect("dirty source worktree");

    if let Err(err) = exec_async(vec![
        "worktree",
        "add",
        "wt-fuse-branch",
        "--fuse",
        "--create-branch",
        "feature/fuse-wt",
        "--from",
        &seed_revision,
    ])
    .await
    {
        panic!("fuse add with create-branch should succeed: {err}");
    }

    let mount_path = default_fuse_workspace(repo_dir.path(), "wt-fuse-branch");
    assert!(is_mounted(&mount_path), "FUSE workspace must be mounted");
    assert!(
        try_write_probe(&mount_path),
        "FUSE workspace must support I/O"
    );

    assert_eq!(
        fs::read(mount_path.join("seed.txt")).expect("materialized target branch"),
        b"seed\n"
    );
    assert_eq!(
        fs::read(repo_dir.path().join("seed.txt")).expect("source contents unchanged"),
        b"source-dirty\n"
    );
    assert_eq!(
        fs::read(&source_index).expect("source index after overlay checkout"),
        index_before
    );
    assert_eq!(
        util::working_dir(),
        source_root_before,
        "request destination scope must be restored"
    );
    assert_eq!(
        util::storage_path(),
        source_storage_before,
        "source common storage must remain pinned"
    );
    assert!(
        fs::read_dir(mount_path.join(".libra/worktree"))
            .expect("opaque container mask")
            .next()
            .is_none()
    );
    let state = read_fuse_state();
    assert_eq!(state.worktrees.len(), 1);
    assert_eq!(state.worktrees[0].branch, "feature/fuse-wt");

    exec_async(vec!["worktree", "remove", "wt-fuse-branch"])
        .await
        .expect("remove branch test mount");
}

/// Regression (W3 §C.7): the fuse build REPLACES the worktree subcommand
/// surface, and its `Repair` variant must accept the same optional path as
/// the legacy command — `libra worktree repair <path>` restores a linked
/// worktree's gitdir identity in `--features worktree-fuse` builds too. No
/// FUSE mount is involved; this guards the CLI surface only.
#[test]
fn repair_path_restores_identity_in_fuse_build() {
    let dir = tempdir().expect("tempdir");
    let main = dir.path();
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], main), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "t"], main),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@t"], main),
        "email",
    );
    fs::write(main.join("a.txt"), "a").expect("seed file");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], main), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], main),
        "commit",
    );

    let wt = main.join("wt-fuse-repair");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "fuse-repair",
                "--path",
                wt.to_str().unwrap(),
            ],
            main,
        ),
        "worktree add (non-fuse) in fuse build",
    );
    let id_file = wt.join(".libra").join("worktree_id");
    let original_id = fs::read_to_string(&id_file)
        .expect("gitdir id")
        .trim()
        .to_string();
    fs::remove_file(&id_file).expect("drop id file");

    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "repair",
                "--path",
                wt.to_str().unwrap(),
                "--confirm",
            ],
            main,
        ),
        "worktree repair <path> in fuse build",
    );
    let restored = fs::read_to_string(&id_file)
        .expect("restored id")
        .trim()
        .to_string();
    assert_eq!(restored, original_id, "identity restored from the registry");
}

/// Full v2 `operation` audit row tuple:
/// `(op_id, kind, command_name, status, description)`.
#[cfg(unix)]
type OperationAuditRow = (String, String, Option<String>, String, Option<String>);

/// Read every row from the repository's `operation` table without filtering by
/// `command_name` or `kind`, preserving SQL `NULL` values as `None`.
#[cfg(unix)]
async fn repair_audit_rows(repo: &Path) -> Vec<OperationAuditRow> {
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};

    let url = format!("sqlite://{}", repo.join(".libra/libra.db").display());
    let mut opts = ConnectOptions::new(url);
    opts.sqlx_logging(false);
    let conn = Database::connect(opts).await.expect("open repo db");
    conn.query_all_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        "SELECT op_id, kind, command_name, status, description FROM operation ORDER BY op_id",
    ))
    .await
    .expect("read operation audit rows")
    .iter()
    .map(|row| {
        (
            row.try_get_by_index::<String>(0).expect("op_id"),
            row.try_get_by_index::<String>(1).expect("kind"),
            row.try_get_by_index::<Option<String>>(2)
                .expect("command_name"),
            row.try_get_by_index::<String>(3).expect("status"),
            row.try_get_by_index::<Option<String>>(4)
                .expect("description"),
        )
    })
    .collect()
}

/// Validate the exact `op_id` delta emitted by a single `worktree repair`
/// invocation under the v2 Operation audit contract:
/// - exactly one newly added `kind='command'` row with `command_name=Some("worktree")`
///   and `status == expected_status`;
/// - any other newly added row must be a terminal `kind='external_snapshot'` row
///   with `status='success'`, `command_name=Some("external.snapshot")`, and
///   `description=Some("External workspace change detected")`.
#[cfg(unix)]
fn validate_repair_audit_diff(
    before: &[OperationAuditRow],
    after: &[OperationAuditRow],
    expected_status: &str,
) -> Result<(), String> {
    use std::collections::BTreeSet;

    let before_ids: BTreeSet<&str> = before.iter().map(|row| row.0.as_str()).collect();
    let added: Vec<&OperationAuditRow> = after
        .iter()
        .filter(|row| !before_ids.contains(row.0.as_str()))
        .collect();

    let mut command_rows = Vec::new();
    for row in &added {
        let (op_id, kind, command_name, status, description) = row;
        match kind.as_str() {
            "command" => command_rows.push(*row),
            "external_snapshot" => {
                if status != "success" {
                    return Err(format!(
                        "external_snapshot row {op_id} must have terminal status 'success', got '{status}'"
                    ));
                }
                if (command_name.as_deref(), description.as_deref())
                    != (
                        Some("external.snapshot"),
                        Some("External workspace change detected"),
                    )
                {
                    return Err(format!(
                        "external_snapshot row {op_id} has invalid metadata: ({command_name:?}, {description:?})"
                    ));
                }
            }
            other => {
                return Err(format!(
                    "unexpected operation kind '{other}' in repair audit delta (op_id={op_id})"
                ));
            }
        }
    }

    if command_rows.len() != 1 {
        return Err(format!(
            "expected exactly 1 added command row, found {}: {command_rows:?}",
            command_rows.len()
        ));
    }
    let (op_id, _, command_name, status, _) = command_rows[0];
    if command_name.as_deref() != Some("worktree") {
        return Err(format!(
            "command row {op_id} must have command_name=Some(\"worktree\"), got {command_name:?}"
        ));
    }
    if status != expected_status {
        return Err(format!(
            "command row {op_id} expected status '{expected_status}', got '{status}'"
        ));
    }
    Ok(())
}

/// Insert a synthetic v2 `operation` row directly via SQL so tests exercise the
/// real SQLite schema and `repair_audit_rows` SQL decoding (including `NULL`).
#[cfg(unix)]
async fn insert_operation_row_sql(
    repo: &Path,
    op_id: &str,
    kind: &str,
    status: &str,
    command_name: Option<&str>,
    description: Option<&str>,
) {
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};

    let url = format!("sqlite://{}", repo.join(".libra/libra.db").display());
    let mut opts = ConnectOptions::new(url);
    opts.sqlx_logging(false);
    let conn = Database::connect(opts).await.expect("open repo db");
    let repo_id = conn
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT repo_id FROM operation LIMIT 1",
        ))
        .await
        .expect("query repo_id")
        .and_then(|row| row.try_get_by_index::<String>(0).ok())
        .unwrap_or_else(|| "test-repo-id".to_string());
    let zero_oid = "0".repeat(40);
    conn.execute_raw(Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        "INSERT INTO operation (op_id, repo_id, format_version, kind, status, \
         command_name, description, args_digest, actor, worktree_id, scope_kind, \
         scope_provenance, pre_view_oid, post_view_oid, restores_op_id, reverts_op_id, \
         predecessor_map_oid, causal_context_id, restorable, start_ts, end_ts) \
         VALUES (?, ?, 2, ?, ?, ?, ?, NULL, 'test', NULL, 'main', 'declared', ?, ?, \
         NULL, NULL, NULL, NULL, 0, 1, 1)",
        [
            op_id.into(),
            repo_id.into(),
            kind.into(),
            status.into(),
            command_name.map(str::to_string).into(),
            description.map(str::to_string).into(),
            zero_oid.clone().into(),
            zero_oid.into(),
        ],
    ))
    .await
    .expect("insert operation row");
}

#[cfg(unix)]
fn init_repo_with_commit(main: &Path) {
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], main), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "t"], main),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@t"], main),
        "email",
    );
    fs::write(main.join("a.txt"), "a").expect("seed file");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], main), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], main),
        "commit",
    );
}

/// W0 (§C.11, Codex R18): in a `--features worktree-fuse` build the no-arg
/// `worktree repair` runs the core registry repair AND the FUSE state repair
/// inside ONE operation-log audit boundary — exactly one row, closed with the
/// combined outcome. No FUSE mount is involved; this guards the boundary
/// composition only (the FUSE repair mutates `worktrees-fuse.json`).
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn fuse_repair_shares_one_audit_boundary_with_core_repair() {
    let dir = tempdir().expect("tempdir");
    let main = dir.path();
    init_repo_with_commit(main);

    // A duplicated FUSE state entry for the repair to drop.
    fs::write(
        main.join(".libra/worktrees-fuse.json"),
        r#"{"worktrees":[
            {"path":"/wt-a","branch":"b","upper_dir":"/u","lower_dirs":[],"locked":false,"lock_reason":null,"privileged":false,"allow_other":false},
            {"path":"/wt-a","branch":"b","upper_dir":"/u","lower_dirs":[],"locked":false,"lock_reason":null,"privileged":false,"allow_other":false}
        ]}"#,
    )
    .expect("seed fuse state");

    let before = repair_audit_rows(main).await;

    assert_cli_success(
        &run_libra_command(&["worktree", "repair", "--confirm"], main),
        "worktree repair --confirm (fuse build)",
    );

    let data =
        fs::read_to_string(main.join(".libra/worktrees-fuse.json")).expect("read fuse state");
    let state: FuseState = serde_json::from_str(&data).expect("fuse state is valid json");
    assert_eq!(state.worktrees.len(), 1, "fuse repair deduped the state");

    let after = repair_audit_rows(main).await;
    validate_repair_audit_diff(&before, &after, "success").expect(
        "repair must emit exactly one worktree command row closed as success (plus allowed completed external_snapshot rows)",
    );
}

/// The same boundary, failing: a FUSE-state repair error must close the ONE
/// audit row as `failed` and fail the command — the pre-fix shape closed the
/// row as successful (core repair done) and THEN failed the command on the
/// FUSE mutation, leaving the failure unrecorded.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn fuse_repair_failure_closes_the_shared_audit_row_failed() {
    let dir = tempdir().expect("tempdir");
    let main = dir.path();
    init_repo_with_commit(main);

    // Corrupt the FUSE state file so `repair_fuse_worktrees` fails to load it.
    fs::write(main.join(".libra/worktrees-fuse.json"), "{ not json").expect("corrupt fuse state");

    let before = repair_audit_rows(main).await;

    let out = run_libra_command(&["worktree", "repair", "--confirm"], main);
    assert!(
        !out.status.success(),
        "a FUSE-state repair failure must fail the command: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );

    let after = repair_audit_rows(main).await;
    validate_repair_audit_diff(&before, &after, "failed").expect(
        "failed repair must emit exactly one worktree command row closed as failed (plus allowed completed external_snapshot rows)",
    );
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_missing_command() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];
    let after_empty = before.clone();
    let mut after_snapshot_only = before.clone();
    after_snapshot_only.push((
        "op-0002".to_string(),
        "external_snapshot".to_string(),
        Some("external.snapshot".to_string()),
        "success".to_string(),
        Some("External workspace change detected".to_string()),
    ));

    for expected_status in ["success", "failed"] {
        assert!(
            validate_repair_audit_diff(&before, &after_empty, expected_status).is_err(),
            "empty op_id delta must be rejected for expected status '{expected_status}'"
        );
        assert!(
            validate_repair_audit_diff(&before, &after_snapshot_only, expected_status).is_err(),
            "snapshot-only op_id delta without a command row must be rejected for '{expected_status}'"
        );
    }
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_duplicate_command() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];
    for expected_status in ["success", "failed"] {
        let mut after = before.clone();
        after.push((
            "op-0002".to_string(),
            "command".to_string(),
            Some("worktree".to_string()),
            expected_status.to_string(),
            Some("first repair".to_string()),
        ));
        after.push((
            "op-0003".to_string(),
            "command".to_string(),
            Some("worktree".to_string()),
            expected_status.to_string(),
            Some("duplicate repair".to_string()),
        ));
        assert!(
            validate_repair_audit_diff(&before, &after, expected_status).is_err(),
            "duplicate command rows must be rejected for expected status '{expected_status}'"
        );
    }
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_wrong_command_name() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];
    for expected_status in ["success", "failed"] {
        let mut after_wrong = before.clone();
        after_wrong.push((
            "op-0002".to_string(),
            "command".to_string(),
            Some("wrong".to_string()),
            expected_status.to_string(),
            Some("wrong command".to_string()),
        ));
        assert!(
            validate_repair_audit_diff(&before, &after_wrong, expected_status).is_err(),
            "command_name=Some(\"wrong\") must be rejected for expected status '{expected_status}'"
        );

        let mut after_null = before.clone();
        after_null.push((
            "op-0002".to_string(),
            "command".to_string(),
            None,
            expected_status.to_string(),
            Some("null command".to_string()),
        ));
        assert!(
            validate_repair_audit_diff(&before, &after_null, expected_status).is_err(),
            "command_name=None must be rejected for expected status '{expected_status}'"
        );
    }
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_reconcile_row() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];

    // Independent success delta assertion (F16).
    let mut after_success = before.clone();
    after_success.push((
        "op-0002".to_string(),
        "command".to_string(),
        Some("worktree".to_string()),
        "success".to_string(),
        Some("repair".to_string()),
    ));
    after_success.push((
        "op-0003".to_string(),
        "reconcile".to_string(),
        Some("reconcile".to_string()),
        "success".to_string(),
        Some("reconcile".to_string()),
    ));
    assert!(
        validate_repair_audit_diff(&before, &after_success, "success").is_err(),
        "reconcile row must be rejected in success audit delta"
    );

    // Independent failure delta assertion (F17).
    let mut after_failed = before.clone();
    after_failed.push((
        "op-0002".to_string(),
        "command".to_string(),
        Some("worktree".to_string()),
        "failed".to_string(),
        Some("repair".to_string()),
    ));
    after_failed.push((
        "op-0003".to_string(),
        "reconcile".to_string(),
        Some("reconcile".to_string()),
        "success".to_string(),
        Some("reconcile".to_string()),
    ));
    assert!(
        validate_repair_audit_diff(&before, &after_failed, "failed").is_err(),
        "reconcile row must be rejected in failure audit delta"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn fuse_repair_audit_rejects_null_snapshot_metadata() {
    let dir = tempdir().expect("tempdir");
    let main = dir.path();
    init_repo_with_commit(main);

    let before = repair_audit_rows(main).await;
    insert_operation_row_sql(
        main,
        "zzzz-null-snapshot",
        "external_snapshot",
        "success",
        None,
        None,
    )
    .await;
    insert_operation_row_sql(
        main,
        "zzzz-worktree-cmd",
        "command",
        "success",
        Some("worktree"),
        Some("repair"),
    )
    .await;

    let after = repair_audit_rows(main).await;
    let decoded_null = after
        .iter()
        .find(|row| row.0 == "zzzz-null-snapshot")
        .expect("unfiltered SQL helper must return inserted external_snapshot row");
    assert_eq!(decoded_null.0, "zzzz-null-snapshot");
    assert_eq!(decoded_null.1, "external_snapshot");
    assert_eq!(
        decoded_null.2, None,
        "SQL NULL command_name decodes as None"
    );
    assert_eq!(decoded_null.3, "success");
    assert_eq!(decoded_null.4, None, "SQL NULL description decodes as None");

    assert!(
        validate_repair_audit_diff(&before, &after, "success").is_err(),
        "external_snapshot with SQL NULL metadata must be rejected by audit validator"
    );
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_undo_row_on_success() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];
    let mut after = before.clone();
    after.push((
        "op-0002".to_string(),
        "command".to_string(),
        Some("worktree".to_string()),
        "success".to_string(),
        Some("repair".to_string()),
    ));
    after.push((
        "op-0003".to_string(),
        "undo".to_string(),
        Some("undo".to_string()),
        "success".to_string(),
        Some("undo".to_string()),
    ));
    assert!(
        validate_repair_audit_diff(&before, &after, "success").is_err(),
        "undo row must be rejected in success audit delta"
    );
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_undo_row_on_failure() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];
    let mut after = before.clone();
    after.push((
        "op-0002".to_string(),
        "command".to_string(),
        Some("worktree".to_string()),
        "failed".to_string(),
        Some("repair".to_string()),
    ));
    after.push((
        "op-0003".to_string(),
        "undo".to_string(),
        Some("undo".to_string()),
        "success".to_string(),
        Some("undo".to_string()),
    ));
    assert!(
        validate_repair_audit_diff(&before, &after, "failed").is_err(),
        "undo row must be rejected in failure audit delta"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn fuse_repair_audit_accepts_completed_external_snapshot_with_metadata() {
    for expected_status in ["success", "failed"] {
        let dir = tempdir().expect("tempdir");
        let main = dir.path();
        init_repo_with_commit(main);

        let before = repair_audit_rows(main).await;
        insert_operation_row_sql(
            main,
            "zzzz-completed-snapshot",
            "external_snapshot",
            "success",
            Some("external.snapshot"),
            Some("External workspace change detected"),
        )
        .await;
        insert_operation_row_sql(
            main,
            "zzzz-worktree-cmd",
            "command",
            expected_status,
            Some("worktree"),
            Some("worktree repair"),
        )
        .await;

        let after = repair_audit_rows(main).await;
        let decoded_snap = after
            .iter()
            .find(|row| row.0 == "zzzz-completed-snapshot")
            .expect("SQL helper must return completed external_snapshot row");
        assert_eq!(decoded_snap.1, "external_snapshot");
        assert_eq!(decoded_snap.2.as_deref(), Some("external.snapshot"));
        assert_eq!(decoded_snap.3, "success");
        assert_eq!(
            decoded_snap.4.as_deref(),
            Some("External workspace change detected")
        );

        validate_repair_audit_diff(&before, &after, expected_status).unwrap_or_else(|err| {
            panic!(
                "completed external_snapshot with exact metadata must be accepted for '{expected_status}': {err}"
            )
        });
    }
}

#[cfg(unix)]
#[test]
fn fuse_repair_audit_rejects_invalid_external_snapshot() {
    let before = vec![(
        "op-0001".to_string(),
        "command".to_string(),
        Some("commit".to_string()),
        "success".to_string(),
        Some("seed".to_string()),
    )];
    let mutants: &[(&str, &str, Option<&str>, Option<&str>)] = &[
        (
            "running_status",
            "running",
            Some("external.snapshot"),
            Some("External workspace change detected"),
        ),
        (
            "failed_status",
            "failed",
            Some("external.snapshot"),
            Some("External workspace change detected"),
        ),
        (
            "null_command_name",
            "success",
            None,
            Some("External workspace change detected"),
        ),
        (
            "wrong_command_name",
            "success",
            Some("wrong.snapshot"),
            Some("External workspace change detected"),
        ),
        (
            "missing_description",
            "success",
            Some("external.snapshot"),
            None,
        ),
        (
            "wrong_description",
            "success",
            Some("external.snapshot"),
            Some("Unexpected description"),
        ),
    ];

    for expected_status in ["success", "failed"] {
        for &(label, snap_status, snap_cmd, snap_desc) in mutants {
            let mut after = before.clone();
            after.push((
                "op-0002".to_string(),
                "command".to_string(),
                Some("worktree".to_string()),
                expected_status.to_string(),
                Some("repair".to_string()),
            ));
            after.push((
                "op-0003".to_string(),
                "external_snapshot".to_string(),
                snap_cmd.map(str::to_string),
                snap_status.to_string(),
                snap_desc.map(str::to_string),
            ));
            assert!(
                validate_repair_audit_diff(&before, &after, expected_status).is_err(),
                "invalid external_snapshot mutant '{label}' must be rejected for expected command status '{expected_status}'"
            );
        }
    }
}

#[test]
fn fuse_explicit_path_preflight_precedes_branch_and_directory_creation() {
    let repo = tempdir().expect("temp repo");
    init_repo_with_commit(repo.path());
    let target = repo.path().join("recursive-target");
    let registry_before = fs::read(repo.path().join(".libra/worktrees.json")).ok();
    let output = run_libra_command(
        &[
            "worktree",
            "add",
            "rejected",
            "--fuse",
            "--path",
            target.to_str().expect("utf8 target"),
            "--new-branch",
            "feature/rejected",
        ],
        repo.path(),
    );
    assert!(
        !output.status.success(),
        "a target inside the lower tree must be rejected"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("outside every source worktree"));
    assert!(!target.exists());
    assert!(!repo.path().join(".libra/worktree/fuse/rejected").exists());
    assert!(!repo.path().join(".libra/worktrees-fuse.json").exists());
    assert_eq!(
        fs::read(repo.path().join(".libra/worktrees.json")).ok(),
        registry_before
    );
    let branch = run_libra_command(
        &["show-ref", "--verify", "refs/heads/feature/rejected"],
        repo.path(),
    );
    assert!(
        !branch.status.success(),
        "invalid target must not create its requested branch"
    );
}

#[test]
fn fuse_explicit_target_rejects_final_symlink_and_resolved_parent_alias() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let outside = temp.path().join("outside");
    fs::create_dir(&repo).expect("repo");
    fs::create_dir(&outside).expect("outside");
    init_repo_with_commit(&repo);
    symlink(&repo, temp.path().join("repo-alias")).expect("source alias");
    symlink(&outside, temp.path().join("target-link")).expect("final target symlink");
    for target in [
        temp.path().join("repo-alias/recursive"),
        temp.path().join("target-link"),
    ] {
        let output = run_libra_command(
            &[
                "worktree",
                "add",
                "rejected",
                "--fuse",
                "--path",
                target.to_str().expect("target"),
            ],
            &repo,
        );
        assert!(
            !output.status.success(),
            "unsafe alias must fail: {}",
            target.display()
        );
    }
    assert!(!repo.join("recursive").exists());
    assert!(fs::read_dir(&outside).expect("outside").next().is_none());
    assert!(!repo.join(".libra/worktree/fuse/rejected").exists());
}

#[test]
fn fuse_named_controls_preserve_registration_when_cleanup_is_incomplete() {
    let repo = tempdir().expect("temp repo");
    init_repo_with_commit(repo.path());
    let root = repo.path().join(".libra/worktree/fuse/topic");
    let workspace = root.join("workspace");
    let upper = root.join("upper");
    fs::create_dir_all(&workspace).expect("workspace");
    fs::create_dir(&upper).expect("upper");
    let registry = repo.path().join(".libra/worktrees-fuse.json");
    let state = serde_json::json!({"schema_version":1,"entries":[{
        "name":"topic", "path":workspace.canonicalize().expect("workspace path"),
        "branch":"main", "upper_dir":upper.canonicalize().expect("upper path"),
        "lower_dirs":[repo.path().canonicalize().expect("repo path")],
        "locked":false,"lock_reason":null,"privileged":false,"allow_other":false
    }]});
    fs::write(&registry, serde_json::to_vec(&state).expect("json")).expect("registry");
    let repair = run_libra_command(&["worktree", "repair", "topic", "--confirm"], repo.path());
    assert!(
        !repair.status.success(),
        "FUSE identity repair is unsupported"
    );
    assert!(
        String::from_utf8_lossy(&repair.stderr)
            .contains("scoped identity repair is not supported for FUSE worktrees"),
        "the FUSE build must give an actionable repair limitation: {}",
        String::from_utf8_lossy(&repair.stderr)
    );
    assert_cli_success(
        &run_libra_command(
            &["worktree", "lock", "topic", "--reason", "retain"],
            repo.path(),
        ),
        "lock FUSE by name",
    );
    let locked: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).expect("state")).expect("json");
    assert_eq!(locked["entries"][0]["locked"], true);
    assert_cli_success(
        &run_libra_command(&["worktree", "unlock", "topic"], repo.path()),
        "unlock FUSE by name",
    );
    let move_output = run_libra_command(
        &[
            "worktree",
            "move",
            "topic",
            "--path",
            tempdir()
                .expect("temp move")
                .path()
                .to_str()
                .expect("move target"),
        ],
        repo.path(),
    );
    assert!(
        !move_output.status.success(),
        "FUSE move is explicitly unsupported"
    );
    fs::write(workspace.join("unexpected"), b"retain me").expect("unexpected post-unmount data");
    let remove_output = run_libra_command(&["worktree", "remove", "topic"], repo.path());
    assert!(
        !remove_output.status.success(),
        "non-empty workspace must retain registration"
    );
    let retained: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).expect("state")).expect("json");
    assert_eq!(retained["entries"][0]["name"], "topic");
    assert_eq!(
        fs::read(workspace.join("unexpected")).expect("preserved"),
        b"retain me"
    );
    assert!(
        upper.exists(),
        "failed removal must retain writable upper data"
    );
    fs::remove_file(workspace.join("unexpected")).expect("clear unexpected file");
    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "topic"], repo.path()),
        "retry cleanup",
    );
    assert!(!root.exists());
    let removed: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).expect("state")).expect("json");
    assert!(removed["entries"].as_array().expect("entries").is_empty());
}

#[test]
fn fuse_legacy_unnamed_registry_still_supports_path_controls() {
    let repo = tempdir().expect("temp repo");
    init_repo_with_commit(repo.path());
    let storage = repo.path().join(".libra").canonicalize().expect("storage");
    let legacy_root = storage.join("worktrees-fuse/legacy-id");
    let upper = legacy_root.join("upper");
    fs::create_dir_all(&upper).expect("legacy upper");
    let external_dir = tempdir().expect("external mountpoint");
    let mountpoint = external_dir.path().canonicalize().expect("mountpoint");
    let registry = storage.join("worktrees-fuse.json");
    let entry = serde_json::json!({
        "path":mountpoint,
        "branch":"main",
        "upper_dir":upper,
        "lower_dirs":[repo.path().canonicalize().expect("lower")],
        "locked":false,
        "lock_reason":null,
        "privileged":false,
        "allow_other":false
    });
    fs::write(
        &registry,
        serde_json::to_vec(&serde_json::json!({"worktrees":[entry.clone()]})).expect("json"),
    )
    .expect("legacy registry");
    let path = mountpoint.to_str().expect("mountpoint UTF-8");

    let listed = run_libra_command(&["worktree", "list"], repo.path());
    assert_cli_success(&listed, "list legacy FUSE worktree");
    assert!(String::from_utf8_lossy(&listed.stdout).contains(path));
    assert_cli_success(
        &run_libra_command(&["worktree", "lock", "--path", path], repo.path()),
        "lock legacy FUSE worktree by path",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "unlock", "--path", path], repo.path()),
        "unlock legacy FUSE worktree by path",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "remove", "--path", path], repo.path()),
        "remove legacy FUSE worktree by path",
    );
    assert!(
        !upper.exists(),
        "legacy upper was cleaned after unmount proof"
    );
    let removed: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).expect("registry")).expect("updated registry");
    assert!(removed["entries"].as_array().expect("entries").is_empty());

    let missing = repo.path().join("missing-legacy-mount");
    let mut stale = entry;
    stale["path"] = serde_json::json!(missing);
    fs::write(
        &registry,
        serde_json::to_vec(&serde_json::json!({"worktrees":[stale]})).expect("json"),
    )
    .expect("stale registry");
    assert_cli_success(
        &run_libra_command(&["worktree", "prune"], repo.path()),
        "prune missing legacy FUSE mountpoint",
    );
    let pruned: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).expect("registry")).expect("updated registry");
    assert!(pruned["entries"].as_array().expect("entries").is_empty());
}
